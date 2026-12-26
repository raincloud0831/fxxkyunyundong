# fxxkyunyundong

面向 Windows 的校园跑步桌面工作台，云运动平台的第三方开源客户端。个人单账号版，以 GPL-3.0 开源。

[仓库地址](https://github.com/raincloud0831/fxxkyunyundong) · [问题反馈](https://github.com/raincloud0831/fxxkyunyundong/issues) · [许可证](LICENSE)

> 本项目与云运动平台及各学校官方无关。请遵守当地法律法规和学校规定，自行评估使用风险。

## 纯 Rust 桌面客户端（v3.2.0）

本仓库仅包含纯 Rust 桌面客户端（2021 edition，Cargo 单包），不再包含早期 Python 实现：

- **桌面外壳** `src/main.rs`：`tao` + `wry`/WebView2，复用 `static/index.html` 与 `gui/src/bridge.js`；自定义协议 `fxxk://`、IPC 桥接、剪贴板/外链/目录打开、实名水印刷新。
- **业务核心库** `src/lib.rs` 及其模块：账号会话（DPAPI）、7 天设备绑定激活与离线验签、SM2/SM4 上游协议、学校缓存、跑前自检、轨迹生成与体检、跑步任务、运动记录/回放、导出、人脸照片、同设备接管、日志。
- 不再提供命令行客户端，全部功能都在桌面程序内完成。
- 激活码签发工具与签名私钥仅由管理员离线持有，**不随本仓库或发布包分发**；客户端只内置验签公钥。
- 数据文件/目录布局与原版完全兼容：`data/accounts.json`、`data/activation_state.json`、`data/watermark_profile.json`、`data/device_info.json`、`data/run_style.json`、`data/run_schools/`、`data/tracks/`、`data/daily_runs.json`、`data/faces/`、`data/storage/`、`data/logs/app.log`（旧版根目录 `logs/` 启动时自动迁移并入）；`FXXK_DATA_DIR` 等环境变量仍然生效。

## 运行时卡顿修复

原版卡顿的根因均已消除，且沿用后台执行模型：

- **UI 线程零阻塞**：界面线程只做窗口/JS 求值；每个业务 RPC 派发到独立工作线程（`src/main.rs`），结果通过事件循环代理回到页面。启动阶段的激活状态预热与学校列表刷新全部在后台线程执行，窗口立即渲染，不再“白着卡几秒”。
- **设备信息首次获取后缓存**：机器码由主板序列号与 CPU 序列号加盐派生（重装系统后保持不变）；两项序列号任一读取不到或被占位符填充时，回退到系统 `MachineGuid` 加盐派生。机器码只在首次运行时计算一次并写入 `data/device_info.json`；之后每次启动直接读缓存，主程序在首帧渲染前把缓存机器码注入页面，激活页不再停留在“正在读取设备信息…”。旧版缓存（`MachineGuid` + 卷序列号）会在首次启动时自动重算并覆盖。
- **锁内不联网、不等待**：学校缓存刷新在锁外联网（串行刷新锁 + 15s 节流 + 失败 5s 退避），锁内只做内存合并；日志读取、每日已跑缓存、真机回放、激活状态同秒判断均走内存缓存。
- **增量日志**：`logs_tail` 按 `offset`/`id` 只读新增内容，单次最多 512 KB，日志涨到几十 MB 也不会整文件载入或卡住界面。
- **跑步任务后台化**：慢速/快速跑步任务全部在后台线程执行；同一账号同一时间只允许一个任务，进度只写内存任务表，取消通过原子标志逐批协作；退出登录时自动停止当前任务并回写状态。
- **网络健壮性**：读接口 3 次指数退避重试，写接口不重试；连接超时 10s、读写超时 30s；SM2/SM4 加解密与请求头协议与上游保持一致。

## 功能特性

- **设备激活**：首次启动读取设备标识生成机器码并缓存，后续启动直接复用缓存；需要激活时复制机器码并加入 QQ 群 **1138978447** 联系群内负责人获取激活码，激活有效期 7 天。激活以可关闭弹窗提示，不强制激活：未激活仍可使用基础功能，但部分功能受限；激活入口保留在顶栏右上角，激活后解除限制。
- **全局实名水印**：登录或会话恢复成功后，从登录返回结果读取姓名、学号、学校、专业班级，由 Rust 约每 0.4 秒同步资料并调用页面全屏透明水印层（`pointer-events:none`），不创建原生覆盖窗口。前端无法直接写入水印身份。
- **登录与会话**：学号/密码登录、token 接管已有会话、本机账号库（token 与可选密码均用 Windows DPAPI 加密）、自动重登、单账号替换、失败时用只读接口校验 token 并刷新。上游重号学校（如 125 同时对应安徽三联学院与安徽农业大学）全部保留，第 2 所起挂本机别名（如 `125-2`），协议里的 `schoolId` 仍发原值，账号、轨迹与跑步参数按别名独立存放。
- **跑步工作台**：快速/慢速任务、后台轮询进度、当前状态与日志联动；按学校保存配速/步频/步幅与拟真风格，旧出厂值自动迁移。
- **轨迹与路线**：地图逐点绘制、闭合校验、多轨迹管理（保存/覆盖后自动勾选该轨迹，主页提示实时刷新）、法向漂移与换道拟真、真机轨迹回放（内存临时缓存）。未激活时每个跑区最多保存一条轨迹（`license::UNACTIVATED_TRACK_LIMIT_PER_AREA` 开关），激活后自动放开。
- **人脸照片**：面向单账号的单一照片列表（不再区分方案），支持 JPG / PNG / WebP / BMP / GIF / AVIF（自动裁剪为 3:4 竖版并转存 JPEG，透明底自动填白）、格式/比例/大小质检，删除照片会移入系统回收站；未激活随机抽取不去重，激活后先按文件 MD5 去重再轮换取片（一轮内不重复、连续两次不重复）。
- **运动记录与导出**：按月查看记录、达标判定；支持 CSV（带 BOM，Excel 直接打开）/ JSON 导出。
- **同设备登录**：定位 adb、读取设备身份、从 logcat 提取 token 并只读校验；支持手动填 token 与自动下载 platform-tools。
- **“日志”标签页**：立即刷新、清空显示、导出日志、打开日志目录，停留页面时增量刷新 `data/logs/app.log`。

## 从源码构建

环境：Windows 10/11 x64、Rust stable（MSVC 工具链）。不需要 Python 或 PyInstaller。

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build_rust.ps1
```

脚本执行 `cargo build --release`，并把产物复制到 `release\`：

- `release\fxxkyunyundong.exe`（桌面程序）

开发调试：

```powershell
cargo run --release              # 桌面程序
cargo test                       # 单元/集成测试
```

## 打包版直接运行

1. 将 `release\fxxkyunyundong.exe` 放到任意可写目录后双击启动。
2. 首次启动弹出激活窗口，可关闭并继续使用；需要激活时复制自动生成的机器码，加入 QQ 群 **1138978447** 按群内说明获取激活码后粘贴并激活（顶栏右上角可随时重新打开）。
3. 未激活仍可进入登录界面使用基础功能（部分功能受限）；激活成功后解除限制，激活有效时下次启动不再弹出激活窗口。登录后界面自动显示实名水印。
4. WebView2 运行时由 Windows 10/11 自带；如缺失，请安装 Microsoft Edge WebView2 Runtime。EXE 未做商业代码签名，SmartScreen 可能提示未知发布者。

## 激活说明

激活码由管理员离线签发，每个激活码绑定当前设备的机器码，有效期为 7 天，客户端离线验签即可生效。未激活时部分功能受限，界面不作逐项明细提示；激活后自动解除限制。本仓库不包含激活码签发工具、签发私钥与任何激活数据。

## 运行数据

| 场景 | 位置 |
| --- | --- |
| 数据根目录 | EXE 所在目录（便携模式），可用 `FXXK_DATA_DIR` 重定向 |
| 账号/激活/水印等数据 | `data\`（激活状态、账号 token/密码为 DPAPI 密文） |
| 设备身份缓存（首次生成） | `data\device_info.json`（机器码与设备身份） |
| WebView2 数据与缓存 | `data\storage\` |
| 应用日志 | `data\logs\app.log`（5 MB 轮转，保留 2 份；旧版 `logs\` 启动时自动迁移并入） |

默认数据（含日志 `data\logs\`）全部保存在 EXE 同目录的 `data\`，请把程序放在可写目录，不要放在 `C:\Program Files` 等普通用户无写权限的位置。请勿把 `data/` 或任何包含账号、实名信息、激活状态的内容提交到仓库或发给他人。

## 模块结构

```text
src/main.rs          桌面壳：tao/wry 窗口、自定义协议、IPC 路由、水印刷新
src/lib.rs           核心库入口
src/services.rs      登录/会话/凭据/记录详情/日志/桥接分发
src/upstream.rs      上游协议：SM2/SM4、请求签名重试、登录、跑步上报、人脸接口
src/runner.rs        跑步任务调度、后台线程、进度表、取消
src/track.rs         轨迹生成、拟真风格、跑前自检、路线体检
src/faces.rs         人脸照片列表、质检、轮换取片
src/records.rs       今日已跑、真机回放、运动记录、轨迹文件操作
src/run_options.rs   跑步参数保存/旧默认迁移/跑前自检
src/school.rs        学校列表缓存、学校地址解析、会话标记
src/accounts.rs      本机账号会话库
src/activation.rs    机器码、激活码验签
src/license.rs       激活状态持久化、防回拨、实名水印资料
src/secure_store.rs  Windows DPAPI 加密与解密
src/takeover.rs      adb 真机接管登录态
src/exporter.rs      记录导出
src/error.rs         统一错误类型
src/logging.rs       日志宏与落盘
src/paths.rs         数据目录与路径校验
static/index.html    界面（含激活弹窗、登录页、日志页等）
gui/src/bridge.js    注入页面：window.pywebview.api 兼容层与全屏水印层
activation_settings.json  默认激活渠道配置（QQ 群 1138978447）
tests/test_rewrite.rs  激活/水印/日志/导出/桥接回归测试
```

## 第三方依赖与许可

本项目以 GNU General Public License v3.0（GPL-3.0）开源，完整条款见 [LICENSE](LICENSE)。分发衍生作品时请遵守相应的源码提供与相同许可证要求。

Rust 依赖主要包括 `tao`、`wry`（Apache-2.0 / MIT）、`serde`/`serde_json`、`sm2`、`sm4`、`ureq`、`flate2`、`ed25519-dalek`、`md5`、`chrono`、`base64`、`open`、`getrandom`、`windows-sys` 等，均遵循各自开源许可。

## 致谢与声明

人脸照片功能的最初实现来自社区贡献者 [Lunyers](https://github.com/Lunyers)，感谢所有提交问题、建议和 PR 的贡献者。

本项目为第三方开源工具，与云运动平台及各学校官方无关。相关接口、数据与服务归平台及学校所有；请在遵守当地法律法规和学校规定的前提下自行评估使用风险，因使用本项目产生的一切后果由使用者自行承担。本项目按“现状”提供，不附带任何明示或暗示的担保。
