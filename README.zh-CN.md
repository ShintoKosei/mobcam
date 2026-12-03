# Mobcam

<p align="center">
  <img src="logo/logo-mobcam-no-background.png" alt="Mobcam logo" width="200">
</p>

[English](README.md) | 简体中文

把运行 [Moblin](https://github.com/eerimoq/moblin) 的 iPhone 或 iPad 通过 USB 线
变成电脑上的低延迟摄像头。

本仓库包含两个产品，用两种不同的方式做到这一点：

| 产品 | 说明 |
| --- | --- |
| [Mobcam OBS 插件](crates/obs-plugin/) | OBS Studio 里的一种来源类型。支持 macOS、Windows 和 Linux。 |
| [Mobcam 虚拟摄像头](crates/virtualcam/) | 一个 v4l2loopback 摄像头加一个虚拟麦克风，供所有不是 OBS Studio 的程序使用。仅支持 Linux。 |

中文文档：

- [OBS 插件安装与使用](crates/obs-plugin/README.zh-CN.md)
- [音画不同步与延迟问题分析](docs/latency-and-sync.zh-CN.md)

## 已知问题

- 画面和声音之间会残留约 45 毫秒的固定偏移，来源是 AAC 编码器的预填充样本，
  协议里没有携带这个信息。用 OBS 插件设置里的「音频同步偏移」把它调掉。
- 长时间运行时，手机和电脑的晶振频率不完全一致，画面时间戳会缓慢偏离。本仓库
  的时间戳映射已经带漂移校正；如果你用的是没有这个补丁的版本，一小时大约会
  偏出 100 毫秒。
