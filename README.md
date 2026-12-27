# 瞬启 ShunQi

Windows 桌面悬浮球快捷启动与检索工具，基于 Tauri 2 + Rust + 原生 HTML/JS。

## 功能

- 悬浮球快捷菜单：左键打开常用应用/网址/文件夹，右键打开小工具
- 全局检索：支持本地文件（Everything/Everything64.dll）、应用、网址、剪贴板历史
- 内置小工具：剪贴板、截图、录屏、贴图、Toast 提示等
- 单实例互斥、看门狗防卡死、快捷键分发

## 下载安装

在本仓库的 Releases 页面下载 v1.5.6：

| 文件 | 说明 |
|---|---|
| `瞬启_1.5.6_x64-setup.exe` | NSIS 安装包，双击安装 |
| `瞬启-1.5.6-便携版.zip` | 便携版，解压后运行 `瞬启/瞬启.exe` |
| `瞬启-v1.5.6-源码备份.zip` | 源码备份 |
| `SHA256.txt` | 以上文件的 SHA-256 校验值 |
| `使用说明.txt` | 详细使用与自检说明 |

运行环境：Windows 10/11 x64（需要 WebView2）。

## 从源码构建

需要 Node.js 22+、Rust（MSVC toolchain）：

```bat
npm ci
npx tauri build --bundles nsis
```

输出：`src-tauri/target/release/瞬启.exe` 与 `src-tauri/target/release/bundle/nsis/瞬启_1.5.6_x64-setup.exe`。

自检：`瞬启.exe --self-test`（日志输出到 `%TEMP%/shunqi_selftest.log`）。

## 许可

MIT
