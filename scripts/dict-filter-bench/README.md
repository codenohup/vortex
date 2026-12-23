# Vortex #3953 复现与对象存储测试

要回答两个问题。字典里一个值都没匹配时，能少读多少 codes？字典有匹配时，是否让正常扫描变慢了？先确保两个版本返回相同的结果，再看实际读取范围和耗时。

## 版本和进度

- [基线 f2139052d](https://github.com/vortex-data/vortex/commit/f2139052d2723330360a3bf984cf5feea29acfd7) 是做实验时的 develop。
- [候选 bf59bad80](https://github.com/codenohup/vortex/commit/bf59bad801919cef8bf0eb5e0ef10349171567e8) 在 `codenohup/dict-filter-pruning`，相对基线只有一个提交。改动集中在 [dict/reader.rs](../../vortex-layout/src/layouts/dict/reader.rs)。
- `codenohup/dict-filter-bench` 从候选提交分出，额外放了本目录。准备脚本固定前面两个 SHA，实验代码只复制到临时目录。后续提 PR 用候选分支。
- 上一轮测的是修改前的 `a83ae4148`，用内存模拟延迟。最新 review 修改和新增的 S3 读取入口还没在本机编译、复测。上游尚未收到这次实验的评论或 PR。

## 从新机器开始

需要 Git、tar、Python 3.9+、Rust 工具链和 Vortex 的本地编译依赖。仓库固定 Rust 1.100.0。保留提交历史，临时目录需要能执行程序，并有空间放两套 release 构建。以下命令在同一个 shell 中执行。

```sh
git clone --single-branch -b codenohup/dict-filter-bench https://github.com/codenohup/vortex.git vortex-3953
cd vortex-3953
bench="$PWD/scripts/dict-filter-bench"
work=$(mktemp -d)
echo "$work"
sh "$bench/prepare.sh" "$work"
```

脚本把两份源码分别解到 `$work/base` 和 `$work/head`，用相同的 Rust example 各编译一次。只有基线负责写文件。脚本不访问对象存储。四个文件一共约 337 MiB，布局、分段偏移和预期行数在 `$work/fixtures/` 下的日志里。若编译内存不足，可在重试前调低 `CARGO_BUILD_JOBS` 并新建临时目录。

建议先在候选版本跑字典 reader 测试，再用一块数据跑通两个程序。第二条命令将本地文件一次性读进内存，给每次读取加 4 ms 模拟延迟。

```sh
(cd "$work/head" && CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR="$PWD/target" cargo test --locked --release -p vortex-layout --lib layouts::dict::reader::tests::)
python3 "$bench/measure.py" "$work"
```

## 用真实对象存储

这里按 S3 兼容接口接入。需要测试 bucket、区域、可用的前缀和本机访问权限。非 AWS 服务还要明确 endpoint 和寻址方式。Rust 使用 `AmazonS3Builder::from_env()`，可设置 `AWS_DEFAULT_REGION` 和自定义服务的 `AWS_ENDPOINT_URL_S3`。凭据由测试机环境或角色提供，使用临时凭据时带上 session token。避免把凭据、签名 URL、内网地址或含此类信息的日志贴到 GitHub。

用已配置好的上传工具将 `$work/fixtures/fixture-*.vortex` 原样上传到同一个新前缀，保留文件名。下面是 AWS CLI 示例，先换成允许写入的测试位置。自定义服务要让 CLI 和 Rust 连接同一个 endpoint。已有对象时跳过上传，扫描程序只需读取权限。

```sh
prefix="s3://YOUR-BUCKET/vortex-3953/$(basename "$work")"
for file in "$work"/fixtures/fixture-*.vortex; do
    aws s3 cp "$file" "$prefix/$(basename "$file")" || break
done
```

先读最小文件验证访问权限和结果，再单独看 256 块时的读取范围。加 `--s3` 后，通过 `ObjectStoreReadAt` 直接读取对象，模拟延迟为零。每个场景每版预热、计时各一次，不能据此判断小幅性能差异。

```sh
python3 "$bench/measure.py" "$work" --s3 "$prefix"
python3 "$bench/measure.py" "$work" --s3 "$prefix" --chunks 256
```

完整测试包含 2,016 次计时和 168 次预热。按旧模拟记录中对应场景的读取范围估算，两版合计约 98 GiB，实际流量还受预读、重试和元数据请求影响。确认流量预算后再跑，尽量让测试机和 bucket 同区域。

```sh
python3 "$bench/measure.py" "$work" --s3 "$prefix" --full
```

去掉 `--s3 "$prefix"` 可以单独跑完整内存模拟。每次运行都在 `$work` 下新建结果目录。保留 `revisions.txt`、`fixtures/*.txt`、布局日志、`samples.csv` 和 `summary.csv`，再清理临时目录和本次上传的对象。脚本不会自动删除远端数据。

## 为什么这样改

[#3953](https://github.com/vortex-data/vortex/issues/3953) 希望在字典过滤完全落空时跳过 codes。[#8778](https://github.com/vortex-data/vortex/pull/8778) 和 [#10100](https://github.com/vortex-data/vortex/pull/10100) 都已关闭，未合并。后一次讨论希望避免按函数 ID 为 `list_contains` 写特例。这里走通用的字典过滤路径，也覆盖 `in_list`。

一份字典可以对应很多个 codes 块。假设字典里只有 10、20，查询 15。按最小值和最大值无法排除 15，读完字典就能确定整列都没有 15。基线会在字典上计算过滤结果，但后续 split 仍可能请求 codes。这个实验用的是 `VortexFile::scan()` 路径。

1. 方案 A 等字典结果再请求过滤和投影所需的 codes。命中时原本能合并、并发的读取被拆开了。
2. 方案 B 恢复投影侧的提前登记。过滤侧还是可能多等一次远端往返。
3. 方案 C 让最早的几个 split 并发读 values 和 codes。后面的 split 查询同一 reader、同一绑定表达式缓存的匹配掩码。只在结果已成功返回且全为 false 时跳过。结果还没好就照常读，无需专门等字典。这里缓存的是谓词在字典上的结果，生命周期在当前扫描内。

已经发起的预读和合并范围覆盖的字节仍可能到达。小文件即使过滤时省了计算，也可能一块都没少读。最新 review 又补了两点。有些父布局直接调用过滤，必须在登记 codes 请求前检查已知的空结果，因为登记本身就可能触发预读。动态条件会变化，新增测试用 15 变成 10 验证后续命中不会被上一次的空结果误剪。可能报错、空值语义不安全或动态变化的条件继续走逐行路径。

## 数据和对照

默认 writer 启用 `CORE_2026_08_3`。随机数用 xorshift32，种子 1234567。先生成 `city` 的 256 个可能取值（0 到 255 乘 1,000,003），再生成 7 到 97 的 `age`。每个文件共享一份 city 字典。程序检查一个字典值段、指定数量的 codes 段和查询结果。两版读相同的对象，实验期间不要替换它。

| codes 块数 | 行数 | 命中行数 | 文件名 |
| ---: | ---: | ---: | --- |
| 1 | 524,288 | 4,131 | fixture-1.vortex |
| 16 | 8,388,608 | 65,729 | fixture-16.vortex |
| 64 | 33,554,432 | 261,592 | fixture-64.vortex |
| 256 | 134,217,728 | 1,047,764 | fixture-256.vortex |

过滤条件是常量列表中是否包含标量列 `city` 的值。落空用 `list_contains([100000301, 120000361], city)`，两个数都位于 min/max 之内。命中用 `[100000300, 120000360]`，约匹配 0.78% 的行。分别只返回 `city` 或 `age`。64 块时额外测 `in_list`、关闭读取合并、无过滤。内存版还会测零延迟。

## 上次的结果和本次要记录的内容

旧版 `a83ae4148` 在 Apple M4 Pro、24 GiB、macOS 15.6.1 上使用 Rust 1.100.0 release、Tokio 单线程。读的是内存中的文件，每个 `read_at` 用 Tokio 定时器延迟 4 ms，没有磁盘扫描或网络传输。共计时 2,208 次，另有 184 次预热。旧版字典 reader 的 25 个测试通过。这些数字仅作历史参考。

| 旧版模拟，256 块 | 基线中位数 | 旧候选中位数 | 读到的 codes 块数 | 请求字节合计（MiB） |
| --- | ---: | ---: | ---: | ---: |
| 落空，返回 city | 83.34 ms | 21.01 ms | 256 → 62 | 128.04 → 31.01 |
| 落空，返回 age | 228.54 ms | 20.55 ms | 256 → 10 | 152.05 → 20.01 |
| 命中，返回 city | 115.52 ms | 115.09 ms | 256 → 256 | 128.04 → 128.04 |
| 命中，返回 age | 301.17 ms | 301.23 ms | 256 → 256 | 268.57 → 268.57 |

16 块返回 city 时，落空也读了全部 16 块。只有 1 块且命中返回 age 时，中位数从 13.16 ms 增至 13.42 ms。远端复测要保留这些场景，报告命中时的波动和回退。

- 完整模式按对串行、交替先后顺序。每轮每版预热 2 次，计时 24 次。主场景反序再跑一轮，每版合计 48 次，对照场景每版 24 次。原始 CSV 中 `pair <= 0` 为预热。汇总文件按版本给出 P50、P95 和各计数的中位数。
- 两版使用相同的观测包装器，读取并发 16，默认启用 `CoalesceConfig::object_storage()`。每次扫描新建 reader，复用已解析的 footer 和客户端。计时从 `into_stream()` 到收完批次，打开文件、最终解码和校验在计时外。每次核对行数，命中时还逐值校验顺序。结果不代表首次建连、首次打开或冷缓存下的端到端耗时。
- `ranges` 记录每次 `read_at` 的偏移和长度。`bytes` 包含合并间隙、其他列和重复读取。`codes_read` 表示这些范围覆盖的不同 codes 段数。`code_polls` 统计逻辑读取被轮询的次数。包装器通过默认批量实现逐个转发范围，`requests` 表示提交的范围读取次数。要统计 HTTP GET、重试或实际传输量，另看服务端日志。父布局可能影响剪枝计数的归类，不要用 `splits_pruned` 推算节省的字节数。
- 整理结果时写明提交、机器、区域、网络、存储类型、并发和计时边界。先给出 256 块的命中与落空情况，再列小文件、对照组和异常样本。将对象存储实测与模拟结果分开。发到上游之前先检查日志并确认数据可公开。
