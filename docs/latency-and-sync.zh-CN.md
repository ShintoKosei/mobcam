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
| USB 下仍有 60–120 毫秒延迟 | 手机端帧定时器量化 + 编码器一拍 + OBS 异步缓冲 | 见下面「延迟预算」；可关 Buffering、改用 Opus |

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

| 环节 | 代价 | 依据 |
| --- | --- | --- |
| 手机帧定时器量化 | 0–33 毫秒（30 fps） | `VideoUnit.startFrameTimer`，PTS 落在 `1/fps` 网格上 |
| VideoToolbox 编码 | 约 1 帧，16–33 毫秒 | `VideoEncoderSettings.properties()` 设了 `RealTime`，`allowFrameReordering` 默认 false |
| USB 传输 | 1–3 毫秒 | usbmuxd 走 USB 批量端点 |
| 主机读 socket | 0 | `usbmux.rs` 的 100 毫秒只是读超时，数据一到 `read()` 立刻返回，不是轮询间隔 |
| 解码 | 5–10 毫秒 | `codec.rs:127` 设了 `AV_CODEC_FLAG_LOW_DELAY` 且 `thread_type = FF_THREAD_SLICE`，没有帧级流水线延迟 |
| OBS 异步缓冲 | 1–2 帧，16–66 毫秒 | `source.rs:289`，`buffering` 默认 true |
| 合计 | 约 60–120 毫秒 | |

USB 也"有延迟"是正常的：这不是传输慢，而是编码、解码、渲染各占一拍。

### 还有一个隐藏的延迟炸弹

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

## 四、本次改动

| 文件 | 改动 |
| --- | --- |
| `crates/core/src/clock.rs` | 重写时间戳映射：窗口最小值 + 每秒 1 毫秒滑动 + 2 秒重锚；7 个单元测试 |
| `crates/obs-plugin/src/source.rs` | 新增 `audio_offset` 设置（毫秒，−1000–1000），叠加到音频时间戳 |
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
