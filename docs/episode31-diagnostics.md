# 绿果 Core：第 31 集深度播放诊断

## 使用方法

1. 构建并启动本分支的 Windows 绿果 PC 桌面版本；诊断页面与 PC 静态资源一起嵌入 Core 宿主。
2. 在主界面点击“深度诊断”，它会在独立标签页打开工作台。保持该页打开。
3. 回到绿果主界面，播放需要核对的剧集（例如第 31 集）。工作台每 1.2 秒读取核心的内存事件缓冲。
4. 事件流里先按级别筛选 ERROR/WARN，再点选事件查看右侧完整 JSON。可复制单条、所选事件分类、所有错误，也可导出 JSON、Markdown 或 TXT。
5. 若要比较开心果失败轨迹，请用同一集、相同网络和尽可能一致的设备身份配置；比较相同视频 ID 对应的请求、模型、密钥材料格式识别阶段、CENC 索引、Range 和播放器事件。

## 采集类别

- 运行环境与会话：构建环境、浏览器 UA、诊断会话 ID。
- 播放链路与缓存：路由顺序、缓存命中、强制刷新与总耗时。
- 请求与响应：线路方法、端点主机/路径、请求体长度与 SHA-256、HTTP 状态、响应体长度与 SHA-256、业务码和 JSON 结构。
- 设备与身份配置：版本、设备模板、User-Agent、匿名设备字段长度及安全指纹，不直接复制身份凭证。
- 播放模型解析：顶层 JSON 结构、字段类型/键、视频候选数量、清晰度/编码、主备 URL 主机路径、包装材料长度与指纹。
- 受保护媒体元数据与 CENC：材料识别各阶段、MP4 box/moov 定位、索引构建、首片与后续 Range 转换阶段和错误。
- 本地代理与播放器：Range 计划、响应头、实际字节数、上游请求延迟、HTMLVideoElement 的 loadedmetadata/canplay/playing/waiting/error 等事件。

## 数据保存和边界

事件只缓存在 Core 进程内存，最多 20,000 条；关闭 Core 后会清空。导出由用户主动触发。诊断详细记录结构、完整错误文本、字段路径、长度、状态与指纹，但不会写出登录凭证、Cookie、Token、签名参数值或原始解密密钥。


## Windows 虚拟机本地构建（不依赖 GitHub Actions）

前置环境：Windows x64、Rust stable（含 `rustup` / `cargo`）、Visual Studio 2022 Build Tools 的 “Desktop development with C++” 工作负载与 Windows SDK。请从仓库根目录在 PowerShell 执行：

```powershell
Set-ExecutionPolicy -Scope Process Bypass
.\scripts\build-episode31-debug.ps1
```

脚本会执行 `cargo build --workspace --release --target x86_64-pc-windows-msvc`，并把 `lvguo-pc.exe` 与配套 `lvguo_core.dll` 放入 `out\episode31-debug\LvguoPC\`。首次构建需要 Cargo 下载依赖。它不会安装/覆盖正式版，也不会创建 Release。

## 当前诊断目的

先确认绿果成功播放时在哪一步取得可用播放模型、受保护媒体元数据被识别、CENC 索引构建和首帧输出成功；再与开心果同一集的失败日志对照，定位两个实现首次出现不同的阶段。诊断本身不改动播放/解密算法。
