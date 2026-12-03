# Mobcam OBS 插件

<p align="center">
  <img src="../../logo/logo-mobcam-no-background.png" alt="Mobcam logo" width="200">
</p>

[English](README.md) | 简体中文

把运行 [Moblin](https://github.com/eerimoq/moblin) 的 iPhone 或 iPad 通过 USB 线
变成 OBS Studio 里的低延迟摄像头。

## 环境要求

- OBS Studio 28 或更新版本。
- Moblin，并把串流 URL 设为 `mobcam://localhost:7790`。

iPhone 或 iPad 通过 USB 线连接，所以电脑必须能和它通信。每个操作系统需要的组件
不同，见下面的安装小节。

## 安装

每个版本都在
[releases 页面](https://github.com/eerimoq/mobcam/releases)上。下载对应操作系统的
`mobcam-obs-plugin` 文件，然后按下面的步骤操作。安装前请退出 OBS Studio，装完再
重新打开。

### Windows

和 iPhone 或 iPad 通信需要 Apple Mobile Device Service。微软商店里的
[Apple Devices](https://apps.microsoft.com/detail/9np83lwlpz9k) 应用和
[iTunes](https://www.apple.com/itunes/) 都会装上它，二选一即可。把设备连上电脑
一次，解锁并点「信任」。

然后安装插件：

1. 下载 `mobcam-obs-plugin-<version>-windows-x64-Installer.exe`。
2. 运行它，在弹出的权限提示里点「更多信息」，再点「仍要运行」。
3. 选择 OBS Studio 的安装目录，通常是 `C:\Program Files\obs-studio`。安装程序会
   自动填好它找到的目录，如果所选目录里没有 `bin\64bit\obs64.exe` 会给出警告。
   插件会被装进该目录下的 `obs-plugins\64bit` 和 `data\obs-plugins\mobcam`。

如果不想用安装程序，也可以下载
`mobcam-obs-plugin-<version>-windows-x64.zip`，解压到
`C:\ProgramData\obs-studio\plugins`，使插件最终位于
`C:\ProgramData\obs-studio\plugins\mobcam\bin\64bit`。

卸载：在「设置 → 应用 → 已安装的应用」里卸载。

### Linux

和 iPhone 或 iPad 通信需要 `usbmuxd`。Debian 和 Ubuntu 上：

```shell
sudo apt install usbmuxd
```

然后安装插件。Debian 和 Ubuntu 上，下载
`mobcam-obs-plugin-<version>-x86_64-linux-gnu.deb` 并安装：

```shell
sudo apt install ./mobcam-obs-plugin-<version>-x86_64-linux-gnu.deb
```

其它发行版，下载 `mobcam-obs-plugin-<version>-x86_64-linux-gnu.tar.xz` 并解压到
`/usr`：

```shell
sudo tar -xf mobcam-obs-plugin-<version>-x86_64-linux-gnu.tar.xz -C /usr
```

把设备连上电脑一次，解锁并点「信任」。

两种方式都是给发行版自带的 OBS Studio 装插件。以 Flatpak 或 Snap 方式安装的
OBS Studio 只会在自己的沙盒里找插件，找不到它。

卸载：`sudo apt remove mobcam-obs-plugin`；用压缩包安装的，删除
`/usr/lib/x86_64-linux-gnu/obs-plugins/mobcam.so` 和
`/usr/share/obs/obs-plugins/mobcam`。

早期版本把插件和虚拟摄像头一起打包成一个 `mobcam` 包，安装这个包会替换掉它。

### macOS

需要 macOS 12 或更新版本。和 iPhone 或 iPad 通信不需要额外安装任何东西。

1. 下载 `mobcam-obs-plugin-<version>-macos-universal.pkg`。
2. 打开它并按安装程序提示操作。插件已签名并经过公证，会装进当前用户的
   `~/Library/Application Support/obs-studio/plugins`。

第一次连接设备时，解锁并点「信任」。

卸载：删除 `~/Library/Application Support/obs-studio/plugins/mobcam.plugin`。

### 确认安装成功

启动 OBS Studio 并添加一个来源。如果来源类型列表里有 `Mobcam`，说明插件已经加载。

## 界面语言

插件界面会跟随 OBS Studio 的语言。目前提供英文（`en-US.ini`）和简体中文
（`zh-CN.ini`），文件在 `data/locale/` 下。想加别的语言，复制一份 `en-US.ini`
改名成对应的语言代码，把等号右边的文字翻译掉即可，键名不要动。
