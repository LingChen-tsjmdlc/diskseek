# diskseek

独立的全盘文件名索引与搜索工具。

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | **中文** | [日本語](README.ja.md) | [한국어](README.ko.md) | [Español](README.es.md) | [Français](README.fr.md) | [Deutsch](README.de.md) | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## 特性

- **双击就能搜** — Windows 上单个 exe，自动复用或启动索引服务，窗口跟随系统亮暗主题。
- **输入即出结果** — 边输入边返回分页结果，支持按列排序、类型筛选、右键打开或复制路径。
- **一次搜完所有盘** — 配置范围内所有卷共用一份清单，Windows 默认覆盖本机固定磁盘。
- **命令行和脚本也能用** — 七个动作覆盖建索引、常驻、查询、状态、重扫、停止和基准，走同一个本地通道。
- **状态如实可见** — 进度精确到两位小数，对象数实时跳动，采集方式、降级原因和权限状态都写在 `status` 里。
- **开源且可自行构建** — MIT / Apache-2.0 双许可，界面与命令行共用同一套代码；命令行与常驻服务覆盖 Windows、macOS、Linux，桌面界面目前是 Windows。
- **只搜文件名** — 不读文件内容，也不做全文检索。

## 快速开始

Windows 上双击 `diskseek-ui.exe`。它会复用已有的索引服务，否则在后台启动一个。第一次建索引时可以先输入关键词，建完自动出结果。窗口跟随 Windows 亮暗主题，切换后不用重启；关掉窗口不会关掉索引服务。

也可以用命令行：

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` 写出第一份索引，`serve` 一边保鲜一边回答问题，`search` 连上运行中的服务。服务没起来时，`search` 会明确报 `SERVICE_NOT_RUNNING`，不会静默返回旧结果。

## 七个动作

| 动作       | 干什么                           |
| ---------- | -------------------------------- |
| `build`    | 把根目录整个走一遍，写出索引快照 |
| `serve`    | 一直开着，盯磁盘变化并回答查询   |
| `search`   | 查一次                           |
| `status`   | 看状态、进度、对象数和采集方式   |
| `rescan`   | 请求一次重新对账                 |
| `shutdown` | 停掉常驻服务                     |
| `bench`    | 反复查询计时                     |

另有两条 Windows **实验**命令：`index-lab` 建或查一份磁盘上的 SQLite 索引，`serve-disk-preview` 启动使用它的独立服务。两者用自己的通道和数据目录，不替换默认服务。

## 怎么设置

默认配置文件在 `~/.diskseek/config.toml`，`~` 指当前用户主目录。

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| 项                        | 默认值                             | 含义                             |
| ------------------------- | ---------------------------------- | -------------------------------- |
| `roots`                   | 空（Windows 上是本机固定磁盘）     | 要索引的目录                     |
| `excludes`                | `**/.git/**`、`**/node_modules/**` | 跳过的路径规则                   |
| `snapshot_path`           | `~/.diskseek/index/index.snap`     | 索引快照，带 A/B 两个槽位        |
| `socket_path`             | `~/.diskseek/diskseek.sock`        | 界面、命令行与服务之间的本地通道 |
| `service_record_path`     | `~/.diskseek/changes.log`          | 快照之外的变更流水               |
| `state_dir`               | `~/.diskseek/state`                | 运行状态目录                     |
| `reconcile_interval_secs` | `300`                              | 后台对账间隔（秒）               |
| `poll_interval_secs`      | `2`                                | 兜底采集器的轮询间隔             |
| `low_priority`            | `true`                             | 让扫盘线程进 Windows 后台模式    |
| `mft_first`               | `true`                             | 首扫优先用 NTFS 主文件表         |
| `native_collector`        | `true`                             | 使用系统原生变化通知             |
| `index_extra_fields`      | `false`                            | 额外存大小与修改时间             |
| `default_limit`           | `100`                              | 每页结果条数                     |

用 `--config <路径>` 换一份配置；显式给 `--socket <路径>` 时只连接已有服务，不自动启动。

## 索引怎么保鲜

首次扫描优先读 Windows 的**主文件表**（NTFS 卷自己维护的一份名字清单）。文件属性尽量按目录批量读，目录读取按层并发。哪个卷读不了主文件表，只有那个卷退回目录遍历。

之后每个 NTFS 卷各有自己的**变更日志**。日志还齐的卷只补变化；日志断了、盘换了、或者判断不出哪些条目要改，就只重扫那个卷配置的目录。日志读到哪儿，跟索引存在同一份快照里。macOS 用文件系统事件，Linux 监听挂载点；`status` 里的 `collector_mode` 和 `degraded_reason` 会写明当前用哪种、有没有降级。

可执行文件在 Windows 上申请 `highestAvailable`：权限够就读主文件表，标准用户拿不到就退回目录遍历。`status` 的 `elevated` 显示实际权限状态。

## 状态与错误码

| 字段或错误码          | 含义                                                     |
| --------------------- | -------------------------------------------------------- |
| `state`               | `building`、`catching_up`、`ready`、`degraded`、`failed` |
| `fresh`               | 索引是否已追平变化通知                                   |
| `progress`            | 当前阶段和精确到两位小数的百分比                         |
| `file_count`          | 已索引对象数，从当前索引实时刷新                         |
| `SERVICE_NOT_RUNNING` | 通道上没有常驻服务                                       |
| `INDEX_BUILDING`      | 第一份索引还没建好                                       |
| `NEED_FULL_RESCAN`    | 日志已无法证明可以安全追平                               |

字段和校验细节见 [接口说明](../接口说明.md)。

## Windows 桌面界面

窗口由搜索框、结果表和状态栏组成。结果表支持分页、按列排序、类型筛选（全部 / 文件 / 文件夹），右键可以打开或复制路径。状态栏的对象数实时跳动，但不会重刷表格，所以滚动位置和选中行不会被索引更新打断。

从源码启动：

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

界面是独立的 `ui/` crate，和命令行链接同一个 `diskseek` 库，依赖 `gpui-kit` 0.12.0。

## 从源码构建

| 需要    | 版本                              |
| ------- | --------------------------------- |
| Rust    | edition 2024（stable 工具链）     |
| Windows | MSVC 生成工具（命令行与界面都要） |
| CMake   | 仅界面自带依赖需要                |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

离线构建和依赖规矩见 [构建与贡献](../构建与贡献.md)。

## 性能实测

Windows 发布版，同一台机器，`C:` 是固态盘。默认模式不打扰前台工作，关闭 `low_priority` 则全速运行。

| 范围       | 对象数   | 默认    | `low_priority = false` |
| ---------- | -------- | ------- | ---------------------- |
| 主目录 `~` | 171.1 万 | 53.0 秒 | 26.6 秒                |
| 整盘 `C:/` | 245.0 万 | 89.9 秒 | 33.4 秒                |

`low_priority = true` 时，扫描期间系统磁盘队列长度平均 0.17，普通优先级是 0.50，空载是 0.00。以上是首次扫描耗时；日志完整时重启后的追平要短得多。

## 项目结构

```
src/
  core/       JSON、正则、进度、错误、本地通道
  config/     配置与数据目录
  scan/       扫描、变更记录、采集器、按卷分组
  index/      内存索引、快照、磁盘索引
  platform/   Windows / macOS / Linux 平台代码
  serve/      常驻服务与磁盘索引预览
  main.rs     命令行
ui/           Windows 桌面界面
docs/         构建指南与接口说明
```

## 文档

- [构建与贡献](../构建与贡献.md) — 环境、离线构建、基准、验收
- [接口说明](../接口说明.md) — 配置、进度、日常命令

## 许可证

[Apache-2.0](../../LICENSE-APACHE) 与 [MIT](../../LICENSE-MIT) 双许可。
