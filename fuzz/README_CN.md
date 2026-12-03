# rsext4 模糊测试

[English](README.md) | 中文

本目录是 `rsext4` 的 `cargo fuzz` 目标，除一个以外，都把任意字节作为磁盘内容交给解析和挂载路径，检查它们在恶意或损坏的镜像上只返回错误，不崩溃、不越界、不无限循环。另一个目标 `power_loss` 把输入字节作为在新建卷上执行的操作序列。

本目录有自己的 `[workspace]`，不属于仓库工作区，`cargo xtask` 不构建它；它需要夜间工具链和 `cargo-fuzz`（`cargo install cargo-fuzz`）。

每个目标的主体是 `src/targets.rs` 中同名的函数，`fuzz_targets/` 下的文件只用 `fuzz_target!` 包装它。其他模糊测试工作区可以依赖本 crate（`rsext4-fuzz`）并调用 `rsext4_fuzz::targets::<目标>` 来运行相同的目标。

## 目标

| 目标 | 输入 | 覆盖的路径 |
|---|---|---|
| `superblock` | 1024 字节超级块 | 解码、校验和、块大小、块组数、几何检查 |
| `group_descriptor_table` | 超级块后接块组描述符表 | 按超级块给出的描述符大小和块组数解码每个描述符 |
| `extent_tree` | 一个 extent 树节点（`i_block` 的 60 字节或一个整块） | `ExtentTree::parse_node` |
| `directory_block` | 一个目录块 | 线性目录项遍历、目录块和 HTree 校验尾 |
| `htree_lookup` | 整个镜像 | 只读挂载后对每个目录逐名 `lookup_child`，索引目录走 HTree 查找 |
| `mount_and_walk` | 整个镜像 | 只读挂载，有界遍历目录、元数据、extent、扩展属性和文件内容 |
| `journal_replay` | 整个镜像 | 读写挂载（需要恢复时重放日志），读根目录后卸载 |
| `power_loss` | 块大小、提交方式，随后每个选择一个字节 | 经公开接口执行随机文件操作，任意两个操作之间可能掉电：每次掉电都挂载设备的一份副本，任何文件都不得读到另一个文件的数据 |

遍历有上限（最多 512 个 inode，每个文件最多读 256 KiB），单个输入不会因镜像过大或目录成环而拖住一次迭代。

`power_loss` 的主体是 `../tests/power_loss_fuzz/model.rs` 中的模型，测试 `../tests/power_loss_fuzz.rs` 以固定种子运行同一模型。该目标最多读取 1024 字节，最多 146 个操作，使单个输入在数秒内结束。

## 种子语料

```sh
sh make-seeds.sh            # 写入 ./corpus/<目标>/
```

脚本用 `mke2fs`（e2fsprogs 1.47 或更新）和固定时间生成几个小镜像：1 KiB 和 4 KiB 块、有无 `metadata_csum`、一个由 `e2fsck -D` 建立索引的大目录，以及一个带一条已提交日志事务、需要恢复的镜像。每个解析器目标的种子从这些镜像中截取。

`power_loss` 的种子提交在 `seeds/power_loss/`：每种块大小和提交方式各一个，取固定种子测试所用生成器的前五十步；另有一个在 `../CHANGES.md` 的修复 29 之前会失败的序列。libFuzzer 需要这些种子：没有种子时它从几个字节的输入开始，连两个操作都不够。

## 运行

```sh
cargo fuzz run -O mount_and_walk corpus/mount_and_walk -- -max_total_time=600 -max_len=600000
```

整镜像目标需要把 `-max_len` 设为不小于种子镜像的大小（`journal_replay` 的种子为 3 MiB）。

```sh
mkdir -p corpus/power_loss
cargo fuzz run power_loss corpus/power_loss seeds/power_loss -- -max_total_time=600 -max_len=1024
```

失败的 `power_loss` 输入会在 panic 信息之前打印它的操作，每次重放结果相同。设置 `RSEXT4_POWER_LOSS_TRACE` 后，每个操作开始时也会打印，可以看出不结束的运行停在哪里：

```sh
RSEXT4_POWER_LOSS_TRACE=1 cargo fuzz run power_loss artifacts/power_loss/<输入>
```
