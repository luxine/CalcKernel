# 变更日志

这里记录 CalcKernel 面向用户的重要变更。

## 0.16.0 — 通用循环与向量化优化器

0.16.0 扩展了 O3 对符合条件循环形态的优化，同时保持 CalcKernel 的源代码与 ABI 契约。
不支持的情况继续使用标量路径。

- 共享的 canonical-loop、affine memory-access 与 bounded dependence analysis 能发现比以往
  固定循环形态更多的向量化候选。支持的 lowering 范围仍有界；这不是任意 affine 或控制流优化。
- 候选选择综合 exact、proven-bounded、profile-estimated 或 unknown trip 信息、实际标量尾部、
  目标成本与结构性代码增长。Profile estimate 可以影响收益判断，但不能建立合法性；每个生成的
  候选都会经过独立检查。
- Native O3 在选择向量宽度时考虑循环持续执行的成本，在 AArch64 上用向量寄存器累加符合
  条件的模整数和，并允许展开较短的定长向量循环。表达式把索引用作数据时，Native 和
  WebAssembly SIMD128 都保留每次迭代各自的索引值。
- x86-64 基线目标的 O3 使用高字交织和精确减法，将符合条件的无符号 32 位向量
  转换为双精度浮点数，保持原有的 CPU 基线和浮点要求。
- 在 macOS ARM64 上，Native O3 为符合条件的无符号加法溢出检查循环调整标量
  指令调度。CPU 基线与溢出行为保持不变。
- Native 多版本构建把目标选择逻辑内联到冷路径分派入口。并发的首次调用仍只发布一个兼容的
  目标，后续调用直接使用缓存的函数指针。
- 受支持的矩阵列与 normalization 路径复用经过检查的向量化机制。Stencil 合法性使用共享检查器，
  但源码暴露仍限制在支持的 3x3 interior。其他不支持的访问形态和操作继续使用标量执行。
- 保持严格浮点顺序、整数行为、checked failure 顺序、runtime guard 和标量回退。源语言语法、CLI、
  public C/Native/Runtime/WebAssembly ABI、KIR v3 与 WebAssembly metadata schema 2 均未改变。
  Native cache key 包含更新后的 optimizer identity，因此不同规则生成的旧缓存条目不会复用。

## 0.15.2 — WebAssembly 性能与正确性更新

本补丁版本优化符合条件的 WebAssembly kernel，同时保持现有语言、CLI、公共 ABI、严格浮点
行为以及 `baseline`/`simd128` 特性边界。不适用的情况继续使用安全的标量路径。

- 为符合条件的矩阵、stencil 和其他数值 kernel 增加受证明约束的向量与标量 lowering。
  优化保持输入顺序、边界与 alias guard、整数回绕和严格浮点求值语义。
- 严格 11-kernel 套件的开发候选证据包含两次相互独立的七轮测试。每次测试包含 66 项
  backend/profile/负载结果，全部正确性检查通过，且 profile 比较均可进行。与等价的
  Clang/Rust WebAssembly 实现中较快者相比，baseline 吞吐
  几何平均为 1.117× 和 1.118×（最慢项为 0.920× 和 0.914×）；SIMD128 为 1.016× 和
  1.008×（最慢项为 0.923× 和 0.920×）。报告声明源码 checkout 干净，提交为
  `08292f18b6374f9636bae5ab07fbfcb8e9e30091`，`ckc` 二进制 SHA-256 为
  `5db7c4db4146dda00020941f1047a1ade794741374e9446af4b2669de8979e3b`，报告中的候选版本仍为
  `ckc 0.15.1`；两份报告 SHA-256 分别为
  `ed56abd762d3d02404ae92b09ce213f8e8ef95f378020dea0f4b7355f302351e` 和
  `4384dc2262a4a967a40d1b6f04096235def2b51408c12ae9c363c7946243378b`。二进制与源码的对应关系
  无法独立验证；以精确的二进制哈希为准。这些是开发候选结果，
  并非 v0.15.2 正式发布 archive 的实测结果。测试方法与当前公开结果见[性能指南](https://calckernel.org/zh-CN/docs/performance/)。
- 热调用比较不含编译、进程启动、fixture I/O、WebAssembly 实例化、内存增长和报告生成。
  同一候选测试中，baseline 与 SIMD128 模块分别为 28,325 和 34,941 字节；实测模块编译
  约为 0.16–0.18 ms。首次调用成本因负载而异（例如 baseline matmul 约 43.95 ms，SIMD128
  matmul 约 20.58 ms）。这些冷启动成本和模块体积与热吞吐分开报告，不作为追平结果。

## 0.15.1

这是 0.15 系列首个正式发布版本，延续不可移动的 `v0.15.0` tagged source snapshot
中的 compiler 与 WebAssembly 功能。该版本还修复了 release workflow 对 annotated tag
的校验，同时保留精确 tag source 与全部现有发布门禁。

- 包含可选的 WebAssembly `simd128` profile，以及对符合条件的复制和字节填充采用的 O3
  Bulk Memory 路径；不符合条件时仍使用标量代码。
- 包含将 verified KIR 直接 lowering 为 WAT 与 binary module 的能力，同时保持导出函数签名
  和 caller-owned memory 不变。`ck.wasm.target` custom-section metadata 使用 schema 2。
- Apple M5 Max、Node.js 24.14.0/V8 本地测试中，O3 `simd128` map 对 4,096–65,536
  个元素的 `i32` 数据测得 3.1–6.0×，`f64` 数据测得 2.2–2.8×。这些热内核测量不含编译、
  实例化和数据准备时间；结果来自单台机器和 runtime，不代表 Wasm 的普遍性能。

## 0.15.0 — 仅标记源码，未发布

不可移动的 `v0.15.0` tag 记录了这段 source history。其 workflow 未创建官方 GitHub
Release，也未发布 compiler archive 或 checksum；该 source 已由 0.15.1 延续。

- 新增可选的 WebAssembly `simd128` profile。在 O3 下，符合条件的连续 slice 映射，以及
  `i32`/`u32` 模 2^32 求和与求积归约可使用 SIMD；不支持的情况和标量余数部分保持原有行为。
- 默认 `baseline` 与可选 `simd128` profile 均允许 Bulk Memory。对于符合条件的复制与字节填充，
  O3 可使用带 guard 的 `memory.copy` 和 `memory.fill` 路径；条件不满足时保留原标量循环。
- WebAssembly emission 现在直接将 verified KIR lower 为 WAT 与 binary module，采用 structured
  control flow、直接 binary encoding，并改进循环地址 lowering。
- 导出函数签名和 caller-owned memory 保持不变。`ck.wasm.target` custom-section metadata
  升级到 schema 2，用于标识所选 Wasm feature profile。
- Apple M5 Max、Node.js 24.14.0/V8 上的本地测试中，O3 `simd128` map 对 4,096–65,536
  个元素的 `i32` 数据测得 3.1–6.0×，`f64` 数据测得 2.2–2.8×。这些是单台机器、单种 runtime 的热内核结果，
  不含编译、实例化和数据准备时间，也不代表 Wasm 的普遍性能。

## 0.14.0

- 修复 PGO-generation library 在 build 后收集目录变为不可写时的 flush 状态：现在返回
  directory failure（43），不再把它当作十六次随机名称冲突后返回 write failure（44）。
  成功发布的 shard 和真正的名称冲突重试保持不变；public Native C ABI 1、Runtime ABI 2
  与 profile wire format 不变。
- 保留 0.13.0 的普通编译、PGO、multiversion 与同一组六平台 Native 能力。离线
  Auto-Tuning 延期：`ckc tune` 和 `ckc build --tune-use` 明确失败且不产生输出副作用。
  本版本不声称新的 optimizer 加速或调优门禁通过。

## 0.13.0

- 新增确定性的 CK 自有 `CKPART01` shard 与 `CKPROF01` workload profile，提供安全的
  directory collection、canonical merge/inspect，以及 transactional `ckc pgo build` 工作流。
- 新增 non-proof profile analysis、由独立 checker 验证的 O2 late machine layout，以及
  O3 guarded specialization、inline、unroll、SLP 与 Loop SIMD。Profile 只能影响收益判断，
  不能建立安全事实。
- 新增显式 `--cpu multiversion` Native build：包含 portable baseline、受预算约束且已验证的
  feature variant、baseline-safe process-local detector、稳定 public thunk，以及
  executable/dynamic/static named-object assembly。
- 新增真实 library generation workflow 与 full-identity `ck_profile_flush_*` control symbol；
  最终 profile-use artifact 不包含 counter、profile path、writer 或 generation runtime。
- Private LLVM bridge 更新到 ABI 4、KIR 更新到 v3、Native object cache 更新到
  `CKCOBJ03` key/manifest schema 4。Public Native C ABI 1 与 Runtime ABI 2 保持不变，
  0.12 source 与 observable semantics 继续兼容。
- 新增闭合的 profile/target/dispatch/cache identity、corruption/mutation test、transactional
  multi-file output，以及 schema-8 performance 与 exact-SHA release audit。
- Auto-Tuning、indirect-call promotion、scalable KIR vector 与 adaptive JIT PGO 当时仍属
  未来工作。

## 0.12.0 - 尚未发布

- 新增 KIR v2 fixed-vector/mask instruction，以及由固定 LLVM 22.1.8 导出的确定性
  Native `KirTargetProfile` capability/cost 数据。
- 新增 transactional、由独立 checker 验证的 O3 specialization、受控 full/partial
  unroll、SLP 与 Loop SIMD frontier，并提供单调 analysis budget 和稳定 optimization
  explanation。
- 新增 integer/strict element-wise f64 arithmetic、supported cast、pure compare/select
  diamond、splat 与 contiguous memory 的 unit-stride Loop SIMD；strict f64 保持逐元素
  顺序且不启用 fast math。
- 新增以原 scalar loop 为 fallback 的 total runtime alias versioning、scalar epilogue，
  以及精确 unchecked modular u32 add/multiply reduction。Checked failure、effect、
  unsupported recurrence/scan、C 与 WebAssembly 仍保持 scalar。
- Private LLVM bridge 更新到 ABI 3，KIR identity 更新为 `kir-v2`，Native object cache
  更新为 `CKCOBJ02` key/manifest schema 3；public Native C ABI 1、Runtime ABI 2、source
  syntax、diagnostic 与 checked first-error behavior 保持不变。
- 新增 KIR/pre-LLVM/object structural evidence、fixed-seed O0/O3 differential、mutation、
  target-feature containment 与 schema-7 performance gate 输入。PGO/multiversioning 和
  Auto-Tuning 仍是未来工作。

## 0.11.0 - 尚未发布

- 新增显式 `unsafe fn` contract，支持 affine range requirement、`multiple_of`、
  `noalias`、alignment 与 slice memory-effect ceiling；unsafe call 必须位于
  `unsafe { ... }` statement 中，executable `main` 仍必须为 safe。
- 新增 deterministic `emit-kir` inspection、verified fact/effect summary、携带证明的
  guard-elimination explanation，以及输出 `CKR0007` 的 opt-in Native contract sanitizer。
- 用 C、WebAssembly、Native LLVM 共用的单一 verified KIR pipeline 取代旧 target-neutral
  MIR optimizer；semantic MIR 与稳定 `emit-mir` 仍负责 source order 和 first-error boundary。
- 新增 scalar/path、region alias 与 Memory SSA、interprocedural effect、loop、
  GVN/load-forwarding/dead-store、LICM 及可审计 backend fact。
- Native C ABI 保持 1；private LLVM bridge 与 runtime ABI 更新为 2，Native cache/codegen
  identity 使用 KIR v1。
- 新增 fixed-seed differential/mutation suite、pre-LLVM fact audit，以及相对固定 Clang 和
  精确 CalcKernel 0.10 的 performance gate。

## 0.10.0 - 2026-08-27

- 新增无参数 internal `main`、`ckc run` 与 Native executable output。
- 新增 signed/unsigned integer、`f64`、boolean、newline 的确定性 Native print builtin；
  library、C、WASM root 拒绝可达 print。
- 以固定 LLVM 22.1.8 structural codegen、ORC、archive writer 与进程内 LLD 取代产品
  Clang subprocess。
- `ckc build --kind` 扩展到 executable、dynamic、static、object；dynamic 仍为默认，
  `build-llvm` 成为 deprecated compatibility alias。
- Native object/static/dynamic export 统一为 generated-header Native C ABI，包含 target ABI
  classification 与 checked status thunk。
- Native 新增 checked overflow/slice bounds，并保持 C `CK_Status` meaning 与 first-error order。
- 新增 isolated run child、安全 persistent object cache、固定 runtime diagnostic/status、eager
  symbol resolution 与 JIT page-permission audit。
- 新增 checked/unchecked C-oracle performance gate，以及六 host functional、artifact、dependency、
  provenance 与 immutable release gate。
- 保留 `main` 与七个 print builtin 名称，将 Native target 限制为 host，退出 standalone LLVM
  export-shape promise，并保持 `emit-c` source-only。迁移见兼容性策略。

## 0.9.0 - 2026-08-26

- 新增 `while` 循环内的结构化控制语句 `break` 与 `continue`。
- 新增显式 `void` 过程、空 `return;` 以及过程调用语句。
- 新增非 owning 的 `slice<T>` 值、`slice(data, len)` 构造、索引、`.data` / `.len`
  访问，以及写作 `items[start..end]` 的半开 sub-slice。
- C backend 新增可选的 `--bounds checked` slice 边界检查；unchecked 仍是默认值，
  WASM 与 LLVM 会拒绝 checked bounds。
- 冻结原生 C、WebAssembly 与 LLVM 输出路径及其 V0.9 ABI。
- 按稳定的 compiler、contract、example、benchmark 与 test 职责整理仓库，同时保持
  compiler 的公共行为不变。
- 冻结 V0.9 兼容边界：`0.9.x` patch release 保持已接受源码、diagnostic ID、CLI
  行为、文本 MIR 和已记录 ABI contract 的向后兼容。后续 `0.10.0` 只可在提供迁移
  指南时引入已记录的破坏性变更；长期兼容承诺从未来的 `1.0.0` 开始。
- 为 macOS、Linux、Windows 的 arm64 与 x64 提供经过验收的原生 `ckc` 发布归档及
  SHA-256 checksum。
