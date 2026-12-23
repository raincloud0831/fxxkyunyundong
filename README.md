# fxxkyunyundong

面向 Windows 的校园跑步桌面工作台，云运动平台的第三方开源客户端。个人单账号版，以 GPL-3.0 开源。

[仓库地址](https://github.com/raincloud0831/fxxkyunyundong) · [问题反馈](https://github.com/raincloud0831/fxxkyunyundong/issues) · [许可证](LICENSE)

> 本项目与云运动平台及各学校官方无关。请遵守当地法律法规和学校规定，自行评估使用风险。

## 本版本特性

- **Rust 图形界面**：桌面外壳由 Rust（`tao` + `wry` / 系统 WebView2）实现，不再使用 PyQt6 图形运行时；复用现有 HTML/CSS/JS 界面，视觉与交互保持一致。
- **单 EXE 交付**：Python 业务后端在编译期内嵌进 Rust 主程序，对外只发布一个 `fxxkyunyundong.exe`；首次启动自动释放到 EXE 同目录的 `data\runtime\` 后运行，无需相邻的 DLL、脚本或 sidecar 文件。业务后端通过 stdio JSON-RPC 与 Rust 通信，不加载 PyQt6 / QtWebEngine，不监听网络端口。
- **设备激活**：启动自动读取设备标识生成机器码，按授权渠道获取的激活码离线校验；激活有效期 7 天，未激活时进入激活页。业务后端对每次调用再次校验激活状态。
- **全局实名水印**：不改变原登录逻辑。登录或会话恢复成功后，自动从登录返回结果读取姓名、学号、学校、专业班级，由 Rust 注入固定全屏透明水印层（`pointer-events:none`）平铺显示在整个界面；不创建原生覆盖窗口，不会拦截鼠标或键盘。
- **“日志”标签页**：左侧“系统”分组下的“日志”页是唯一日志界面，支持立即刷新、清空显示、导出日志、打开日志目录，停留页面时每秒增量刷新 `logs/app.log`；界面下方不再有 CLI / 运行日志控制台。
- **保留全部现有功能**：登录、轨迹绘制、跑步参数、人脸方案、运动记录、导出、同设备登录等业务逻辑保持原样。

## 打包版直接运行

打包产物为单个 `release/fxxkyunyundong.exe`（约 32.2 MB，二进制不入库，需本地构建或从 Releases 获取）：

1. 下载单个 `fxxkyunyundong.exe`，放到任意可写目录后双击启动；首次启动会自动释放内置业务后端，通常比后续启动多几秒。
2. 首次启动显示激活页，复制自动生成的机器码，按授权渠道获取激活码后粘贴并激活。
3. 激活成功后直接进入原登录界面（不再弹出首次使用提示）；激活有效时，下次启动自动跳过激活页。按原有方式使用学号和密码登录后，界面自动显示实名水印。
4. WebView2 运行时由 Windows 10/11 自带；如缺失，请安装 Microsoft Edge WebView2 Runtime。EXE 未做商业代码签名，SmartScreen 可能提示未知发布者。

### 体积与内存对比（本机实测）

| 指标 | PyQt6 单文件版 | Rust 单 EXE 版 |
| --- | --- | --- |
| 磁盘占用 | 280.1 MB | **单个 EXE 32.2 MB**（Rust 宿主 0.92 MB + 内嵌业务后端 31.3 MB，约 -88%） |
| 应用进程树私有内存 | 347.4 MB | 约 150.7 MB（约 -57%） |
| 应用进程树工作集 | 495.7 MB | 约 440.3 MB（约 -11%，WebView2 共享页占比较高） |

## 架构

```text
gui/src/main.rs       tao 窗口、wry/WebView2 宿主、IPC 路由、外链/目录/剪贴板、水印资料轮询、WebView2 启动参数
gui/src/backend.rs    内嵌业务后端、首次启动释放到数据目录，启动进程并管理 NDJSON stdio RPC
gui/src/bridge.js     注入页面：模拟原 window.pywebview.api，并维护全屏透明水印层
backend_server.py     Python 业务后端：激活门禁二次校验，调用原 bridge.Bridge 方法
static/index.html     原有界面（含激活页、原登录页、日志标签页等）
```

- 水印资料保存在 `data/watermark_profile.json`；Rust 约每 0.4 秒检查变化并调用页面水印函数刷新，每约 1.6 秒重新确认水印层存在。水印层固定在页面最上层、`pointer-events:none`，切换页面/弹窗/主题均保留，且不参与系统鼠标命中。
- 激活状态使用 Windows DPAPI 加密保存，并记录最近可信时间；明显时间回拨或状态损坏会要求重新激活。
- 激活页、加群提示、日志页等前端逻辑与 Rust 桥接解耦，业务调用仍由 Python 层统一处理。

## 从源码构建

环境：Windows 10/11 x64、Rust stable（MSVC 工具链）、Python 3.10+、PyInstaller。

```powershell
python -m pip install -r requirements.txt pyinstaller
powershell -ExecutionPolicy Bypass -File scripts\build_rust.ps1
```

脚本先打包不含 PyQt6 的 Python 业务后端并放入编译期嵌入目录，再执行 `cargo build --release`，最终只输出单文件 `release/fxxkyunyundong.exe`。

开发模式可直接运行：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build_rust.ps1 -BackendOnly
cargo run --manifest-path gui\Cargo.toml --release
```

`-BackendOnly` 会先准备内嵌业务后端文件，之后可直接 `cargo run`。也可用环境变量 `FXXK_BACKEND_EXE` 指定外部后端路径用于调试。原 PyQt6 源码入口 `python fxxkyunyundong.py` 仍保留，作为回退版本。

## 运行数据

| 场景 | 位置 |
| --- | --- |
| 单 EXE 数据根目录 | EXE 所在目录（默认即当前所在目录，便携模式） |
| 账号/激活/水印等数据 | `data\`（激活状态为 DPAPI 密文，与 Python 版目录结构一致） |
| WebView2 数据与缓存 | `data\storage\` |
| 单 EXE 运行时释放的业务后端 | `data\runtime\fxxkyunyundong-backend-<摘要>.exe` |
| 应用日志 | `logs\app.log`，业务后端日志 `logs\rust-backend.log` |
| 源码运行 | 项目根目录的 `data/`、`logs/`（与单 EXE 布局一致） |

默认数据保存在 EXE 同目录的 `data\` 与 `logs\`，因此请把单 EXE 放在可写目录，不要放在 `C:\Program Files` 等普通用户无写权限的位置。可用环境变量 `FXXK_DATA_DIR` 重定向数据根目录。请勿把 `data/`、`logs/` 或任何包含账号、实名信息、激活状态的内容提交到仓库或发给他人。

## 原项目使用流程

1. **登录**：输入学号、密码并选择学校；也可以填写自定义设备名或设备 ID，或使用“同设备登录”接管已登录的安卓设备。勾选“记住密码”后，登录态失效时会自动重登。
2. **准备轨迹**：在“轨迹绘制”中逐点绘制跑区路线并保存，可以保存多条；也可以使用真机轨迹回放，从自己的真实记录中提取走线形状。
3. **设置参数**：在“跑步参数”中调整配速、步频、步幅和拟真风格；在首页选择跑区、轨迹和目标距离。
4. **开始跑步**：选择快速或慢速模式。任务在后台执行并显示进度，底部“运行日志”会自动展开。
5. **查看结果**：在“运动记录”中查看成绩与轨迹，按需导出 CSV 或 JSON。

## 功能概览（原有业务）

| 模块 | 提供的能力 |
| --- | --- |
| 账号与会话 | 本机单账号；token 和可选密码使用 Windows DPAPI 加密；支持自动重登；再次登录会替换旧账号 |
| 跑步工作台 | 快速/慢速任务、后台轮询进度、当前状态与日志联动 |
| 轨迹与路线 | 地图逐点绘制、闭合校验、多轨迹管理、法向漂移与换道拟真、真机轨迹回放 |
| 跑步参数 | 按学校保存配速、步频、步幅及拟真风格，可调「整场横向偏移」与「圈内摆动」 |
| 人脸方案 | 多套独立方案、批量添加、格式/比例/大小质检、抽查点轮换且一轮内不重复 |
| 运动记录 | 按月查看记录、达标印章、速度着色轨迹；默认 OpenStreetMap，可选高德底图 |
| 本机与界面 | 浅色/深色主题、设备身份管理、独立“日志”标签页、数据仅保存在本机 |

高德底图或卫星图需要自行申请 Web端(JS API) Key，域名白名单留空；默认开放地图无需 Key，两种底图都按 GCJ-02 坐标对齐。

## 许可证

本项目以 GNU General Public License v3.0（GPL-3.0）开源，完整条款见 [LICENSE](LICENSE)。分发衍生作品时请遵守相应的源码提供与相同许可证要求。

第三方依赖遵循各自许可：Rust GUI 使用 `tao`、`wry` 等（Apache-2.0 / MIT）；原业务依赖包括 `requests`（Apache-2.0）、`pydantic`（MIT）、`gmssl`（MIT）、`geographiclib`（MIT）；回退版使用 PyQt6 / PyQt6-WebEngine（GPLv3 或商业双许可）。

## 致谢与声明

人脸方案的最初实现来自社区贡献者 [Lunyers](https://github.com/Lunyers)，感谢所有提交问题、建议和 PR 的贡献者。

本项目为第三方开源工具，与云运动平台及各学校官方无关。相关接口、数据与服务归平台及学校所有；请在遵守当地法律法规和学校规定的前提下自行评估使用风险，因使用本项目产生的一切后果由使用者自行承担。本项目按“现状”提供，不附带任何明示或暗示的担保。
