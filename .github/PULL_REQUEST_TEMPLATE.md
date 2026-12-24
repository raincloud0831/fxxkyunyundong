about: 提交 Pull Request 前请先阅读这份清单
title: ""
labels: []
assignees: []
---

## 这个 PR 做了什么

<!-- 一两句话说明目的；关联的 Issue 用 "closes #123" 自动关闭 -->

## 改动类型

- [ ] 修 Bug
- [ ] 新功能
- [ ] 界面 / 交互
- [ ] 文档 / 注释
- [ ] 构建 / 打包
- [ ] 其他：

## 影响范围

<!-- 勾选涉及的部分，方便判断回归风险 -->

- [ ] `src/main.rs` / `gui/src/bridge.js`（桌面壳、IPC 桥接、实名水印）
- [ ] `src/services.rs` / `src/upstream.rs`（业务桥接、登录与上游协议）
- [ ] `src/records.rs` / `src/track.rs` / `src/trackgen.rs` / `src/runner.rs`（轨迹、跑步任务、记录回放）
- [ ] `src/faces.rs` / `src/license.rs` / `src/activation.rs` / `src/paths.rs`（人脸、激活、数据路径）
- [ ] `src/accounts.rs` / `src/secure_store.rs` / `src/takeover.rs`（本机凭据、DPAPI、同设备登录）
- [ ] `static/index.html`（界面）
- [ ] `Cargo.toml` / `Cargo.lock` / `scripts/build_rust.ps1` / 文档
- [ ] 其他：

## 自测情况

<!-- 写清楚你跑了什么、怎么验证的 -->

- [ ] `cargo check --all-targets` 通过
- [ ] `cargo test --all-targets` 通过
- [ ] `gui/src/bridge.js` 或 `static/index.html` 的 JS 改动已做语法检查
- [ ] 实际启动客户端并操作过改动的路径（登录、绘制轨迹、跑步任务、导出等）
- [ ] 说明：<!-- 具体测了什么；若本地有签发工具源码，可注明是否额外跑了 --features admin-issuer -->

## 数据安全

- [ ] 没有把 `data/`、`logs/`、`secrets/`、私钥 `*.pem`、token、密码、实名信息或浏览器数据带进提交
- [ ] 没有提交签发工具源码、界面或构建产物
- [ ] 新增的本机存储仍走 DPAPI 或明确说明原因

## 备注

<!-- 兼容性、数据迁移、已知限制等需要特别注意的地方 -->
