# EventMesh Rust SDK 的 Agent 开发指引

本 crate 独立于主仓库的 Gradle 构建体系。修改代码前，请先阅读项目自带的权威文档，不要在这里重复抄写内容：

- [README.md](README.md) —— 支持的 features、安装方式与公开行为说明。
- [CONTRIBUTING.md](CONTRIBUTING.md) —— 环境依赖、本地检查命令、端到端测试、文档分工与代码规范。
- [ARCHITECTURE.md](ARCHITECTURE.md) —— 协议边界、代码生成机制，以及各传输层的内部实现约束。
- [examples/README.md](examples/README.md) —— 可运行的示例程序及对应的 feature 参数。

以上文档是唯一权威来源。只有那些实在不适合放进贡献指南或架构文档、且专门针对编码 Agent 的约定，才需要补充到本文件中。
