about: 提交 Pull Request 前请先看这份清单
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
- [ ] 打包 / 构建
- [ ] 其他：

## 影响范围

<!-- 勾选涉及的部分，方便我判断回归风险 -->

- [ ] `track_gen.py`（轨迹生成）
- [ ] `bridge.py` / `api.py` / `services.py`（桥接与业务）
- [ ] `accounts.py` / `face_profiles.py` / `secure_store.py`（本机数据与凭据）
- [ ] `static/index.html`（界面）
- [ ] `一键运行.bat` 或依赖配置

## 自测情况

<!-- 你跑了什么、怎么验证的；有 `_selftest` 里的用例更好 -->

- [ ] `python -m py_compile` 通过
- [ ] 前端 `node --check` 通过（若改了 JS）
- [ ] 实际登录 + 提交跑过一遍（涉及上报逻辑时）
- [ ] 说明：<!-- 具体测了什么 -->

## 数据安全

- [ ] 没有把 `data/`、`logs/`、`accounts.json`、token、密码、人脸照片或浏览器数据带进提交
- [ ] 新增的本机存储仍然走 DPAPI 或明确说明原因

## 备注

<!-- 任何需要我注意的地方：兼容性、迁移、已知限制 -->
