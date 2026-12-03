# 音画不同步与延迟：问题定位

这份文档记录对 Mobcam 音画不同步（A/V desync）和 USB 连接下仍有延迟这两个问题的
排查结论，以及本次提交里做的改动。所有结论都能在仓库代码或 Moblin 源码里找到对应
位置。

## 结论速览

| 现象 | 根因 | 处理 |
| --- | --- | --- |
| 声音比画面晚约 40–50 毫秒 | AAC 编码器的预填充（priming）样本，协议不携带这个延迟 | 新增「音频同步偏移」设置，设成 −45 左右 |
| 用一段时间后越来越不同步，偶尔"啪"地跳一下 | 视频时间戳跟手机晶振走，OBS 的音频走采样计数，两者频率差会累积；超过 70 毫秒时 OBS 硬对齐一次 | 时间戳映射改成带漂移校正 |
| 卡顿、切镜头、重连之后偏移量变了一个值 | 旧实现按"两次时间戳差超过 5 秒"重新锚定，整条时间线平移，而 OBS 的音频时间线不跟着平移 | 重锚阈值改成 2 秒，且只认"到达时间"偏离，不认流内的间隔 |
| USB 下画面仍有 100 毫秒左右延迟 | 采集 1–2 帧 + **编码 2–4 帧** + 解码 1 帧，链路本身只占 1–3 毫秒。编码器缓冲是最大的一块：Moblin 没设 `MaxFrameDelayCount`、`EnableLowLatencyRateControl`、`PrioritizeEncodingSpeedOverQuality`，还开着 1 秒窗口的 ABR 泄漏桶 | 见第三、七节。同架构能压到 60–70 毫秒；10–30 毫秒只有真 UVC 摄像头能做到 |

## 一、链路和时间戳

```
iPhone: 采集 → VideoUnit 帧定时器（生成 PTS）→ VideoToolbox 编码 → MobcamStream
        → 监听 127.0.0.1:7790
   ↓ usbmuxd（USB 批量传输）
PC:    usbmux 客户端 → Session 读消息 → FFmpeg 解码 → Sink → OBS
```

Moblin 端两个流的时间戳是**同源**的，这点很关键，说明协议设计本身没有错：

- 视频：`VideoUnit.handleFrameTimer()` 用 `1/fps` 的定时器驱动，PTS 是
  `outputCounter / fps + startPresentationTimeStamp`，而 `startPresentationTimeStamp`
  取的是 `CMClockGetHostTimeClock()`，即手机的 host clock；偏差超过 `deltaLimit` 时
  会往回或往前挪一格对齐真实时间。
- 音频：`AudioUnit.captureOutput` 里 `syncTimeToHost()` 把音频设备时钟换算成同一个
  `CMClockGetHostTimeClock()`，再由 `AudioEncoderRingBuffer` 以 1024（AAC）/ 960
  （Opus）个样本为一块，PTS 取块首样本的时间。

两个流都在手机 host clock 上，所以主机端只要**用一个统一的映射**把 PTS 换成本机
时间，音画就应该是同步的。`crates/core/src/clock.rs` 就是干这个的，OBS 插件里
`Output::video` 和 `Output::audio` 共用同一个 `Clock`（`crates/obs-plugin/src/source.rs`），
这点是对的，改动后保持不变。

## 二、音画不同步的三个来源

### 1. AAC 预填充：约 45 毫秒的固定偏移

AAC-LC 编码器有前视（lookahead），常见值是 2112 个样本，48 kHz 下约 44 毫秒。
MP4 用 edit list 把这段丢掉，Moblin 的 mobcam 协议只传 `AudioSpecificConfig`，
没有任何字段描述编码器延迟，主机端也就无从补偿。FFmpeg 解出来的第一帧里就带着
这段填充样本，于是**音频内容整体比它的时间戳晚约 45 毫秒**。

这个问题没法在解码端猜准（不同设备、不同采样率不一样），所以做法是给用户一个
手动旋钮：新增 `audio_offset` 设置，单位毫秒，叠加到音频时间戳上。

### 2. 长时间漂移：视频跟手机晶振，音频跟声卡

OBS 的 `source_output_audio_data()`（`libobs/obs-source.c`）对音频做了平滑：

```c
if (uint64_diff(in.timestamp, os_time) < MAX_TS_VAR) {   /* MAX_TS_VAR = 2 秒 */
    source->timing_adjust = 0;
    using_direct_ts = true;
}
...
} else if (diff < TS_SMOOTHING_THRESHOLD) {              /* 70 毫秒 */
    in.timestamp = source->next_audio_ts_min;
}
```

意思是：音频第一包用我们给的时间戳定位，之后只要和"按采样数推算出来的时间"偏差
不到 70 毫秒，就用**采样数**那条时间线，把我们给的时间戳覆盖掉。而视频每一帧都用
我们给的时间戳。

于是：视频时间线的速率 = 手机晶振，音频时间线的速率 = 本机声卡。两颗晶振差
20–50 ppm 很常见，折算下来一小时 70–180 毫秒。偏差到 70 毫秒时 OBS 会硬对齐一次，
听感上就是"啪"地跳一下，然后再慢慢偏。

旧实现是**一次性锚定**：第一帧到达时算出偏移量，之后一直用这个偏移量，靠手机晶振
推进。所以这条漂移没有任何机制去纠正。新实现把它改成：

- 每帧算一次「如果这帧的时间戳等于它的到达时间，偏移量应该是多少」；
- 维护一个 10 秒窗口内的最小值 `floor`（取最小 = 取传输最快的那次，代表真实延迟下限）；
- 偏移量以**每秒最多 1 毫秒**的速度朝 `floor` 滑动。

1 毫秒/秒 相当于 1000 ppm 的速率修正，远大于晶振漂移，但相对帧间隔只有 0.1%，
看不出来。漂移被抵消之后，视频时间线的速率就等于本机时钟，音频不会再被 OBS 硬对齐。

### 3. 重新锚定会把偏移量改掉

旧实现的判断是「和上一帧的 PTS 差超过 5 秒就重新锚定」。问题在于这个"上一帧"是
两个流共用的：一次卡顿、切镜头、手机端重建帧定时器，都可能让某条流的 PTS 跳变，
触发重锚。

重锚本身对两个流是等价的（共用映射），但 OBS 那边**音频不会跟着重锚**——它的音频
时间线是按采样数自走的。于是重锚平移多少，音画就偏多少，而且要等到偏差超过 70
毫秒才会被 OBS 拉回来。这就是"卡一下之后对不上嘴"的来源。

新实现改成：只有当**到达时间**和当前偏移量的偏差超过 2 秒（和 OBS 的 `MAX_TS_VAR`
一致）才重锚；流内 PTS 跳变（例如 5 秒的停顿）不再触发重锚，因为停顿之后 PTS 和
到达时间是同步跳的，偏差本来就是 0。

另外，重连时 `Output` 会重建、`Clock` 会重置，等于再锚一次。OBS 那边的音频时间线
不会重置，所以每次重连都可能换一个偏移值。新实现里首次锚定的偏差会被上面的滑动
机制慢慢吃掉，重连后的偏移量会回到同一个值。

## 三、延迟预算

### 视频：一拍一拍算下来是 4–7 帧

| 环节 | 代价 | 依据 |
| --- | --- | --- |
| iOS 摄像头采集 | 1–2 帧 | `AVCaptureSession` 的固有流水线，Moblin 改不了 |
| 特效渲染 | 0 | `VideoEffectsProcessor.render()` 在没有特效、画布尺寸一致、无旋转镜像时直接返回原 buffer（`guard !enabledEffects.isEmpty || ...` 那个提前返回），一帧都不加。开了特效才走 Metal，约 1 帧 |
| VideoToolbox 编码 | **2–4 帧** | 这一项原先估成 1 帧，是错的。`VideoEncoderSettings.properties()` 只设了 `RealTime`、`ProfileLevel`、`ExpectedFrameRate`、`MaxKeyFrameIntervalDuration`、`AllowFrameReordering`、`PixelTransferProperties` 和 ABR 的 `AverageBitRate + DataRateLimits`；**没有**设 `MaxFrameDelayCount`，**没有**设 `EnableLowLatencyRateControl`，**没有**设 `PrioritizeEncodingSpeedOverQuality`。详见下面「编码器的缓冲深度」 |
| USB 传输 | 1–3 毫秒 | usbmuxd 走 USB 批量端点，lockdownd 往返实测 0.62 / 0.74 / 1.00 毫秒（min / median / max），链路不是瓶颈 |
| 主机读 socket | 0 | `usbmux.rs` 的 100 毫秒只是读超时，数据一到 `read()` 立刻返回，不是轮询间隔 |
| 解码 | 1 帧 | `codec.rs:127` 设了 `AV_CODEC_FLAG_LOW_DELAY` 和 `FF_THREAD_SLICE`，没有帧级流水线延迟。硬解会用它把 `ulMaxDisplayDelay` 压到 0，代价是每帧一次 GPU→CPU 拷贝 |
| OBS 异步缓冲 | 0 | 本机场景已经是 `"buffering": false`，这一项不占 |
| 合计（60 fps，实测约 6 帧） | 约 100 毫秒 | |
| 合计（30 fps） | 约 130–230 毫秒 | |

两点需要澄清：

- 内置摄像头**不经过** `VideoUnit` 的帧定时器（`startFrameTimer` 只服务于
  `bufferedVideoBuiltins` 和补帧逻辑，内置摄像头是 `captureOutput` 直接送进编码器），
  所以视频路径上没有"网格量化"这一项。
- 视频延迟的大头在手机上（采集 + 编码 3–6 帧），USB 只占 1–3 毫秒。所以"插上 USB
  就该没有延迟"这个预期本身不成立；能压的是编码器缓冲深度、帧率，和主机侧那一两帧。

### 编码器的缓冲深度：最大的一块，也是唯一能改的一块

Moblin 给 `VTCompressionSession` 设的属性只有这些（`VideoEncoderSettings.properties()`）：

```swift
.init(key: .realTime, value: kCFBooleanTrue),
.init(key: .profileLevel, value: profileLevel as NSObject),
.init(key: .expectedFrameRate, value: VideoUnit.defaultFrameRate as CFNumber),
.init(key: .maxKeyFrameIntervalDuration, value: maxKeyFrameIntervalDuration as CFNumber),
.init(key: .allowFrameReordering, value: allowFrameReordering as NSObject),
.init(key: .pixelTransferProperties, value: ["ScalingMode": "Trim"] as NSObject),
// 加上 ABR：averageBitRate + dataRateLimits = [1.2 × bitrate / 8 字节, 1 秒]
```

对照 Apple 给低延迟场景准备的三把钥匙，一个都没用上：

| 键 | 作用 | Moblin |
| --- | --- | --- |
| `kVTCompressionPropertyKey_MaxFrameDelayCount` | 限制编码器最多压几帧不出 | 没设，默认无限 |
| `kVTCompressionPropertyKey_EnableLowLatencyRateControl`（iOS 16+） | 换成短窗口码控，不靠攒帧来平滑码率 | 没设 |
| `kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality`（iOS 14+） | 编码器优先出帧而不是保画质 | 没设 |

两处会直接把帧压在编码器里：

1. **ABR 的 1 秒泄漏桶**。`createDataRateLimits()` 生成的是
   `[(1.2 × bitrate) / 8 字节, 1.0 秒]`。这是一个 1 秒窗口的令牌桶——VT 被允许为了
   不超这个桶而推迟出帧。低延迟场景要的是"每帧出来就走"，不是"每秒不超过 N 字节"。
2. **`MaxFrameDelayCount` 默认无限**，硬件编码器本来的管线深度就没人去压。

还有两个顺带发现的问题：

- `expectedFrameRate` 写死成 `VideoUnit.defaultFrameRate`，也就是 **30**，跟实际推流
  帧率无关。推 60 fps 的时候编码器以为自己收 30 fps，码控按 30 fps 分配每帧比特，
  实际却来了两倍的帧——这会触发码率上限，画质掉得比该掉的更狠，也可能让编码器落后。
- `maxKeyFrameIntervalDuration = 2`。1440p 的 IDR 帧体积是 P 帧的十几倍，usbmux 在
  USB 2.0 接口上实测吞吐约 30–40 MB/s，一个 2 MB 的 IDR 要传 50–60 毫秒，这期间后面
  的帧只能排队。**每 2 秒一次、50 毫秒左右的规律性抖动，很可能是"感觉有 100ms+"的
  一部分来源**，而不是平均延迟真有那么高。

### 一次实测（1920x1440 @ 60 fps，HEVC，Moblin 40.1.0）

- OBS 画布 1920x1440 @ 60，和源一致，没有缩放。
- 解码器是 `hevc_cuvid on cuda`（NVDEC）。日志里 `hevc_amf` 先被尝试并失败，那是 AMD 的
  解码器，在 NVIDIA 上必然打不开，随后落到 cuvid，属正常，不影响延迟。
- 100 毫秒出头 = 6 帧，和上表对得上：采集 1–2 帧 + 编码 2–4 帧 + 解码 1 帧。主机侧没有
  明显浪费，剩下的时间几乎全在手机上。

### 队列积压：唯一可能变成几百毫秒的部分

Moblin 的拥塞控制：

```swift
private let congestionThresholeBytes = 10_000_000   // 10 MB
```

`outstandingByteCount` 是"已经交给 NWConnection、还没回调完成"的字节数。主机端一旦
停止读取（OBS 卡住、来源被重建、线程被别的插件堵住），这个数就会涨到 10 MB 才触发
丢帧；8 Mbps 码率下那是 10 秒的视频。而且丢帧之后还要等下一个关键帧，Moblin 默认
`maxKeyFrameIntervalDuration = 2`，最坏再等 2 秒。

也就是说：**USB 下延迟突然变成几百毫秒甚至几秒，多半是这里积压了，不是链路慢。**
建议 Moblin 侧把它改成按时间算（例如 200 毫秒 × 当前码率 ≈ 200 KB），这个改动在
Moblin 仓库，不在本仓库。

为了能把"固有延迟"和"积压"分开，插件现在会在积压时往 OBS 日志里写一行警告：

```
video is 240 ms behind the fastest frame seen, so the pipeline is queueing
```

它比较的是"这一帧到达时间"和"见过的最快到达时间"之差，所以健康状态下是 0，
超过 100 毫秒才报，最多 5 秒一条。看到这行说明主机侧在排队，不是链路问题。

## 四、本次改动

| 文件 | 改动 |
| --- | --- |
| `crates/core/src/clock.rs` | 重写时间戳映射：窗口最小值 + 每秒 1 毫秒滑动 + 2 秒重锚；7 个单元测试 |
| `crates/obs-plugin/src/source.rs` | 新增 `audio_offset` 设置（毫秒，−1000–1000），叠加到音频时间戳；积压超过 100 毫秒时往日志写警告 |
| `crates/obs-plugin/data/locale/zh-CN.ini` | 简体中文界面 |
| `README.zh-CN.md`、`crates/obs-plugin/README.zh-CN.md` | 中文文档 |

没有改动 `buffering` 的默认值。关掉它（`obs_source_set_async_unbuffered(true)`）能
省掉 OBS 侧 1–2 帧缓冲，但 OBS 就不再按时间戳给视频排队，重复帧和撕裂会变多，
音画对齐也更依赖到达时间。这是一个取舍，留给用户自己按场景选。

## 五、怎么自己验证

1. 音画偏移：对着镜头拍一下手，用 OBS 录制，逐帧看声音波形起点和手掌合拢的那一帧
   差多少毫秒，把差值填进「音频同步偏移」（声音晚了就填负数）。
2. 漂移：录 30 分钟以上，每隔 5 分钟拍一次手，看偏移量是否稳定。改动前应该能看到
   单调增大，改动后应该基本不变。
3. 延迟：OBS 里加一个秒表画面（手机显示计时器）和摄像头画面并排，截图对比两个
   数字的差值，就是端到端延迟。
4. 主机侧解码耗时：插件每 10 秒检查一次，平均每帧超过 5 毫秒就往日志写一行
   `decoding takes 12.3 ms a frame on average and 20.1 ms at worst, over 596 frames`。
   有这行说明主机是瓶颈；没有这行说明时间花在手机上（采集和编码）。
5. 传输层：`A:/tmp/mobcam_probe.py` 直接走 usbmuxd 连 7790，打印 hello 往返时间、
   码率、每种消息的频率和到达漂移。**它会踢掉 OBS 的连接**（Moblin 只接受一个 host），
   所以要在停掉 OBS 来源之后跑。
6. 关键帧突发：插件每 30 秒统计一次，写一行
   `keyframes arrive every 2.0 s, 1420 KB on average and 2103 KB at worst`。
   用最大关键帧除以 usbmux 实测吞吐（约 35 MB/s）就是每次突发的排队时间，
   2 MB 约 58 毫秒。这行配合下面第七节的实验，可以判断"体感 100ms+"里有多少是
   平均延迟、有多少是每 2 秒一次的尖峰。

## 六、还能再压的几项（按效果排序）

1. **压编码器的缓冲深度**（在 Moblin 里改，见第七节）。这一项值 2–3 帧，也就是
   30–50 毫秒，是目前最大的单块。
2. **Moblin 里把帧率调到 60**。每帧固定开销减半，30 fps 的 130–230 毫秒变成 100 毫秒。
   代价是码率和发热。
3. **硬件解码不一定要关**。`AV_CODEC_FLAG_LOW_DELAY` 对硬解本身无效，但 FFmpeg 的 cuvid
   解码器会用它把 `ulMaxDisplayDelay` 从 4 降到 0（`cuviddec.c`：
   `(avctx->flags & AV_CODEC_FLAG_LOW_DELAY) ? 0 : CUVID_MAX_DISPLAY_DELAY`），而插件在
   `open()` 之前就设了这个标志，所以硬解这条路径已经是最低延迟配置。它的代价只是每帧
   多一次 `av_hwframe_transfer_data`（1440p NV12 约 4 MB 的 GPU→CPU 拷贝，并且要等 GPU
   排空，折合 0.5–1 帧）。1440p60 下软解更吃 CPU，硬解通常还是划算的。要判断谁快，
   看日志里 `decoding HEVC 1920x1440 in ...` 那行，再对比下面的解码耗时。
4. **关掉「缓冲」**。省 OBS 侧 0–1 帧，代价是重复帧和撕裂变多。本机场景已经是关的。
5. **确认 Moblin 里没开 B 帧**（`allowFrameReordering`）。开了会多 150 毫秒，而且
   `MobcamStream` 明确忽略了解码时间戳偏移。
6. **看日志里有没有 `video is ... ms behind`**。有的话是积压，去查 Moblin 的 10 MB
   阈值，以及主机端有没有别的插件在堵接收线程。

## 七、100 毫秒是不是极限

分三层回答，因为"极限"取决于你问的是哪条路径。

### 第一层：USB 本身不是延迟来源

usbmuxd 在 lockdownd 端口上的往返实测 0.62 / 0.74 / 1.00 毫秒（min / median / max）。
30 Mbps 的码率只占 USB 2.0 批量端点实测吞吐的 9% 左右。连接建立之后就是一条裸字节
管道，没有逐消息开销。**100 毫秒里 USB 占 1–3 毫秒，也就是 2% 上下。**"插上 USB 就该
没延迟"这个预期，在 iOS 这种"先采集、再编码、再封装"的架构里本来就不成立——USB 只换
了最后一根线，前面的 6 帧一帧都没少。

### 第二层：同一套架构，能压到 60–70 毫秒

把上面列的 VT 三个键加上，编码器从 2–4 帧压到 1 帧，就是 30–50 毫秒。加上 OBS 侧的
0–1 帧和 `expectedFrameRate` 的修正，60 fps 下 **60–70 毫秒**是这套架构的现实下限。

再往下压不动了，因为采集端 `AVCaptureSession` 的 1–2 帧是 iOS 的固有流水线，App 改不了。

### 第三层：10–30 毫秒，iPad 作为信号源做不到

10–30 毫秒是"传感器 → USB 直出"的 UVC 摄像头才能有的数字，因为整条路上没有编码器。
iPad 走的是 AVCapture + VideoToolbox，无论如何都要编码，所以：

| 路线 | 现实延迟 | 说明 |
| --- | --- | --- |
| mobcam 现状 | ~100 毫秒 | 编码器默认缓冲策略 |
| mobcam + VT 低延迟键 | **60–70 毫秒** | 需要改 Moblin 并重编 iOS App |
| iPad → HDMI 适配器 → 采集卡 | 40–70 毫秒 | 免编码，但适配器和采集卡各 1–2 帧 |
| 真正的 UVC 摄像头 | 10–30 毫秒 | 只有这条路能到这个量级 |

所以结论是：**100 毫秒不是 USB 的极限，是 Moblin 默认编码器策略的极限。** 压到 60–70
毫秒是确定能做到的，代价是要动 iOS 端代码。想再往下，只能换信号源，不是换参数。

### 先做这个两分钟的实验

不改任何代码，用 Moblin 的设置界面就能判断瓶颈属于哪一类：

| 改动 | 延迟如果明显下降 | 结论 |
| --- | --- | --- |
| 保持 60 fps，分辨率 1440p → 720p | 下降 30 毫秒以上 | 吞吐瓶颈：编码器吃不下 1440p60，调低分辨率或换低延迟键都有效 |
| 保持 1440p，fps 60 → 30 | 上升 30–50 毫秒 | 帧数型：每帧固定开销，说明是管线深度，只能靠 VT 键压 |
| 分辨率帧率都不动，码率 30 Mbps → 8 Mbps | 下降 10 毫秒以上 | 码控/关键帧突发：1 秒泄漏桶和 2 秒 IDR 在起作用 |

三项都不变，就说明延迟是纯固定的管线深度，只能去改 Moblin 的 `properties()`。

### 要改 Moblin 的话，最小补丁

`VideoEncoderSettings.properties()` 里补三行（`VTSessionProperty.swift` 要先加键定义）：

```swift
.init(key: .maxFrameDelayCount, value: 1 as CFNumber),
.init(key: .enableLowLatencyRateControl, value: kCFBooleanTrue),
.init(key: .prioritizeEncodingSpeedOverQuality, value: kCFBooleanTrue),
```

同时把 `expectedFrameRate` 从 `VideoUnit.defaultFrameRate` 换成实际推流帧率。开启
`EnableLowLatencyRateControl` 之后 1 秒泄漏桶不再生效，`dataRateLimits` 可以去掉。

这三行需要 macOS + Xcode 重新编译 Moblin 并装到 iPad 上。本机是 Windows，改不了也验不了，
所以放在这里作为路线图。

### 上游现状（2026-12-04 查证 `eerimoq/moblin`）

结论：**上游还没有实现，而且短期内也不会有。**

- 最新 commit 是 `3fb9cb8`（2026-12-03 17:35Z），改的是 VTuber 轮廓，跟编码器无关。
  本地 `e45b39b` 落后两个 commit，编码器文件没变。
- 直接读 main 分支的 `VideoEncoderSettings.swift`，`properties()` 与本地逐字一致。
  在整个仓库搜索 `MaxFrameDelayCount`、`EnableLowLatencyRateControl`、
  `PrioritizeEncodingSpeedOverQuality`，**三个都是 0 命中**。
- **PR [#520](https://github.com/eerimoq/moblin/pull/520)**「Fix VideoToolbox expected frame
  rate for non-30 FPS streams」和 **PR [#521](https://github.com/eerimoq/moblin/pull/521)**
  「Preserve frame duration when encoding with VideoToolbox」正好对应本文档里发现的
  `expectedFrameRate` 写死 30，以及另一个"传给 `encodeFrame` 的 duration 被丢弃"的问题。
  两者都在 2026-10-26 被关闭，`merged: false` —— 代码没合进去。
- 长流延迟增长的 issue [#414](https://github.com/eerimoq/moblin/issues/414) 和
  [#410](https://github.com/eerimoq/moblin/issues/410) 也一起关掉了（#414 是 `not_planned`）。
  维护者在 #414 里说得很直白：未实测的 PR 不收，
  "try to get your hands on an apple device or ask in Discord if someone is willing to help testing"。
- 当前 39 个 open PR 里没有一个涉及编码器的低延迟设置。

所以不要等上游更新。真要动，路有两条：自己 fork 后加上面三行并用 Xcode 编译；
或者先把 #520 / #521 两个分支（`sm9cc/moblin` 的
`fix/videotoolbox-expected-frame-rate`、`fix/videotoolbox-frame-duration`）cherry-pick 下来，
它们修的是正确性问题，和低延迟改动互不冲突。但两条路都需要真机验证，
这也是上游拒绝合入的原因。

