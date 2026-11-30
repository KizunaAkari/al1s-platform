# AL-1S

AL-1S 提供手机脚本编辑、定时执行、结果查看和 QQ、Discord 消息管理。Linux 终端通过 ADB 连接手机，Android 终端可直接接入平台。

`main` 以 Rust 平台应用为源码基线：后端 Cargo workspace 位于 `backend/al1s-backend/`，包含 `al1s` 和 `al1s-maa`；Vue 前端随 Rust 应用镜像交付。数据库迁移和 ops 兼容工具仍使用现有 Python 实现，Discord、Linux 和 Android 终端保留各自运行时。

用 [AL1S-next.code-workspace](AL1S-next.code-workspace) 打开源码。安装和构建见[部署说明](al1s-deployment/README.md#新环境配置与构建)，问题反馈见 [GitHub Issues](https://github.com/KizunaAkari/al1s-platform/issues)。

完整本机工作区的设计说明在 `docs/design.md`，Codex 开发手册在 `docs/README.md`。
