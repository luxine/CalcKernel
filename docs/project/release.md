# Native `ckc` 0.16 Release Policy

[简体中文](../zh-CN/project/release.md)

CalcKernel releases the native `ckc` executable, source, and documentation. It
does not publish a JavaScript wrapper or registry package.

Version `0.16.0` is an unpublished development release candidate; `0.15.2`
remains the latest published stable release. Candidate preparation does not
publish a release or replace the exact-main-SHA, publishing-disabled preview,
annotated-tag, archive, or post-tag verification requirements below.

The immutable public `v0.15.0` tag records a compiler source snapshot, but it
did not produce an official GitHub Release or compiler archives. Version
`0.15.1` was the first published release in the 0.15 line. Version `0.15.2`
is the WebAssembly performance and correctness update and retains the same
public compatibility boundary. Its release workflow validates annotated tags while retaining the
exact tagged source and all existing release gates. Official compiler archives
are built only from a public compiler commit whose tag matches `Cargo.toml`;
the workflow builds directly from that checked-out source and does not checkout
source from another repository. The schema-7/8 performance gates and six native
hosts remain required release gates; offline Auto-Tuning is deferred. Node/V8
WebAssembly map measurements are workload-specific local observations, not a
portable release threshold or a general speed claim.

The strict 11-kernel WebAssembly parity suite recorded two seven-round
development-candidate runs on Apple M5 Max with Node.js 24.14.0/V8. The
reports declare a clean source checkout at commit
`08292f18b6374f9636bae5ab07fbfcb8e9e30091`, while the binary-to-source
relation is not independently verifiable. The authoritative `ckc` binary
SHA-256 was
`5db7c4db4146dda00020941f1047a1ade794741374e9446af4b2669de8979e3b`; the reports
identify the compiler as `ckc 0.15.1` and have SHA-256 values
`ed56abd762d3d02404ae92b09ce213f8e8ef95f378020dea0f4b7355f302351e` and
`4384dc2262a4a967a40d1b6f04096235def2b51408c12ae9c363c7946243378b`. Baseline geometric means were 1.117× and
1.118× with minima 0.920× and 0.914×; SIMD128 geometric means were 1.016× and
1.008× with minima 0.923× and 0.920×. These exact-candidate records are
development evidence, not measurements of the v0.15.2 release archives. They
measure hot calls and exclude process start, compilation, fixture I/O, module
instantiation, and memory growth. The candidate modules were 28,325 bytes for
baseline and 34,941 bytes for SIMD128; first-call latency is workload-dependent
and remains materially higher for some kernels. Release performance material
must keep these costs separate and may identify archive performance only from
verification bound to that exact release build and its generated modules.

The tag event filter is intentionally broad so invalid release-like tags fail
at the workflow gate. A release must use an annotated tag matching the stable
`vMAJOR.MINOR.PATCH` form and the checked-out Cargo version; `-dev` tags and
lightweight tags are rejected before artifact builds. Manual publishing uses
the same validation.

For a new release, require the schema-7/8 x86-64/AArch64 performance gates, all
six native hosts, and the exact candidate-SHA ten-job CI to succeed. After PR
merge, require a new exact-main-SHA ten-job CI and publishing-disabled
six-platform release preview before creating the annotated tag. Re-recording
evidence after any source or contract change requires rerunning the affected
gates on the new exact SHA.

Repository text checks out with LF endings on every host. Vendored provenance
files retain their original bytes without Git newline conversion; hash checks
compare those exact bytes and never normalize the input to accept a mismatch.

The `native ckc release` workflow is self-contained in this repository and does
not depend on an external source checkout. Every action is pinned to a full
commit. The workflow acquires only the LLVM 22.1.8 source archive named in
`native/llvm/manifest.toml`, verifies its SHA-256, and restores or builds a
manifest-addressed host cache. Its identity also covers every compiled native
runtime and platform-link input, and a newly built prefix is saved immediately
after its manifest and object hashes pass independent validation. The release
prefix is saved before the separate Clang oracle build begins, so an oracle
failure cannot discard the already verified compiler toolchain. Verification
uses a separate pinned Clang oracle prefix.
Distribution builds use the target-minimal `release` profile, which
excludes Clang, and always run `cargo build --release --features
native-toolchain --locked`.
The distributed compiler archive embeds the private generation/dispatch runtime
objects and their required notices so it can build every supported artifact,
but generated user artifacts remain self-contained and gain no new external
runtime dependency.

Windows ARM64 CI and distribution builds use MSVC v143 (14.44.35207) to
bootstrap LLVM. MSVC 14.52.37025 encounters an internal compiler error when
building Clang 22.1.8 for this target. For both the `release` and `oracle`
profiles, CMake runs the native ARM64 compiler and linker. Direct runtime
compilation still uses the x64-hosted ARM64 compiler from the same toolset.
Cargo uses that same MSVC version for the Native C++ bridge on Windows
ARM64, including when the action restores cached prefixes. The CMake
program search path applies only to the LLVM and Clang builds.

Before restoring either prefix, the shared action checks for the matching
v143 ATL headers and ARM64 library required by LLVM's DIA-based PDB reader.
It installs missing ATL components only on GitHub-hosted runners. Each
Windows ARM64 cache key includes the toolset version, CMake host architecture
and SHA-256 of the setup script. Both profiles retain their existing manifest
and object checks. Linux performance jobs keep their existing cache keys and
toolchains.

If the required parallel Native suite fails on Windows, CI replays each test
in a separate process. The replay starts PowerShell from the same Git Bash
environment as the suite and logs each case before it runs. If a native
assertion recurs in isolation, the log identifies the affected test even if the
process exits. A replay cannot turn a failed suite into a passing check.

The Windows ARM64 profile runtime is compiled with
`/forceInterlockedFunctions-`: its freestanding object must use baseline inline
atomics, not MSVC's default outlined CRT helpers. Bootstrap checks the compiled
object's undefined symbols and rejects any `_Interlocked*` import before the
prefix is accepted. This does not raise the supported CPU baseline.

Both macOS CI hosts and release artifact jobs explicitly ad-hoc sign the actual
compiler with hardened runtime and the repository's sole allow-JIT entitlement
before strict signature audits. The signed compiler is the one packaged; testing
only a signed temporary copy is insufficient. This is not Developer ID signing
or notarization, and no signing credentials are required.

Before packaging, each host records `ckc --version --verbose` and `ckc licenses`,
exercises both `ckc run` and a standalone executable produced by
`ckc build --kind executable`, and runs the generated-artifact, compiler
dependency, and JIT memory-permission audits. Linux and Windows releases may
not retain a dynamic non-system C++ runtime; Darwin dependencies must resolve
only to Apple system libraries. macOS additionally tests the hardened runtime
with only the `com.apple.security.cs.allow-jit` entitlement. Its JIT audit
extracts explicit XML and compares canonical binary plists, rather than parsing
version-dependent human-readable `codesign` or `plutil` output. The audit
requires the runtime-capability-consistent Darwin W^X path: either per-thread
`MAP_JIT`, or page-level RW/NX-to-RX/R-NX finalization when per-thread support is
unavailable; an RWX fallback is never accepted. Darwin AOT and ORC objects use
PIC with the Small code model; unoptimized internal calls are checked for
absolute executable-text relocations. Standalone executables test dyld's normal
C-ABI `LC_MAIN` invocation and exact exit/stdio behavior. On a tag run,
verification requires the tag to equal `v` plus the version in `Cargo.toml`
before any artifact job starts. The workflow then builds these six archives:

- `ckc-darwin-arm64.tar.gz`
- `ckc-darwin-x64.tar.gz`
- `ckc-linux-arm64.tar.gz`
- `ckc-linux-x64.tar.gz`
- `ckc-win32-arm64.zip`
- `ckc-win32-x64.zip`

Each archive contains one complete native-enabled `ckc` and has a same-name
`.sha256` sidecar whose recorded path is the archive basename. A manual run with
publishing disabled is the release preview. A tag run verifies the complete set
of six archives and six checksums, rejects an already existing Release, and
creates one GitHub Release from `CHANGELOG.md` with all twelve immutable assets
only after every platform succeeds. Repository write permission exists only in
that final publish job.

Release tags are annotated `vMAJOR.MINOR.PATCH` tags and are never moved. A
published Release or asset is never overwritten. The `v0.15.0` tag remains an
unpublished historical source snapshot; `v0.15.1` is the first published 0.15
release. Any later defect must be fixed in a new patch release. Publication is
all-or-nothing and consists of six archives and their six checksum sidecars.

The [release checklist](release-checklist.md) is the required sign-off record.
