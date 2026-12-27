use std::fs;

use super::support::oracle::repo_root;

fn read(path: &str) -> String {
    fs::read_to_string(repo_root().join(path))
        .unwrap_or_else(|error| panic!("failed to read {path}: {error}"))
}

fn assert_actions_are_commit_pinned(workflow: &str, subject: &str) {
    for line in workflow.lines().map(str::trim) {
        let Some(reference) = line.strip_prefix("- uses: ") else {
            continue;
        };
        if reference.starts_with("./") {
            continue;
        }
        let revision = reference
            .rsplit_once('@')
            .unwrap_or_else(|| panic!("{subject} action is missing a revision: {reference}"))
            .1;
        assert!(
            revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{subject} action must be pinned to a full commit: {reference}"
        );
    }
}

#[test]
fn daily_ci_should_keep_fast_quality_independent_of_llvm() {
    let workflow = read(".github/workflows/ci.yml");

    for required in [
        "name: CI",
        "workflow_dispatch:",
        "workflow_call:",
        "pull_request:\n    branches: [main]",
        "push:\n    branches: [main]",
        "contents: read",
        "cancel-in-progress: true",
        "quality:",
        "name: quality (no native toolchain)",
        "runs-on: ubuntu-24.04",
        "corepack prepare pnpm@9.15.9 --activate",
        "pnpm install --frozen-lockfile --ignore-scripts",
        "working-directory: tests/oracles/typescript",
        "sha256sum --check SOURCE_MANIFEST.sha256",
        "pnpm build",
        "cargo fmt --check",
        "cargo clippy --all-targets --locked -- -D warnings",
        "cargo test --locked",
        "cargo test --release --locked --lib verifier_cache_",
        "cargo build --release --locked",
        "./target/release/ckc emit-c",
        "./target/release/ckc emit-wasm",
    ] {
        assert!(
            workflow.contains(required),
            "daily CI must contain {required:?}"
        );
    }

    let quality = workflow
        .split("  native-integration:")
        .next()
        .expect("quality job before native integration");
    assert_eq!(
        workflow.matches("CALCKERNEL_TS_ROOT:").count(),
        1,
        "the optional TypeScript oracle root must be scoped only to its owning job"
    );
    let workflow_header = workflow
        .split("jobs:")
        .next()
        .expect("workflow header before jobs");
    assert!(
        !workflow_header.contains("CALCKERNEL_TS_ROOT:"),
        "optional TypeScript oracle configuration must not leak into native jobs"
    );
    assert!(
        quality.contains("CALCKERNEL_TS_ROOT: ${{ github.workspace }}/tests/oracles/typescript"),
        "quality must configure the exact repository-owned TypeScript oracle it owns"
    );
    assert!(quality.contains("sha256sum --check SOURCE_MANIFEST.sha256"));
    for forbidden in [
        "--all-features",
        "CKC_LLVM_PREFIX",
        "bootstrap-ckc-llvm",
        "emit-llvm",
    ] {
        assert!(
            !quality.contains(forbidden),
            "fast quality job must remain LLVM-independent: {forbidden}"
        );
    }
}

#[test]
fn typescript_oracle_should_be_an_immutable_repository_fixture() {
    let manifest = read("tests/oracles/typescript/package.json");
    for required in [
        "\"name\": \"calckernel\"",
        "\"version\": \"0.8.0\"",
        "\"packageManager\": \"pnpm@9.15.9\"",
        "\"main\": \"./dist/src/index.js\"",
        "\"ckc\": \"./dist/src/cli.js\"",
        "\"wabt\": \"^1.0.39\"",
    ] {
        assert!(
            manifest.contains(required),
            "TypeScript oracle manifest must contain {required:?}"
        );
    }

    let lock = read("tests/oracles/typescript/pnpm-lock.yaml");
    for required in [
        "wabt@1.0.39:",
        "integrity: sha512-ba+dRL/75VQQY7RkU/CgriGbkoWAfS8TDyUlJfJhJ8KhtXgMl5dhNvoPNUcQ9IWRhW8u41glMSuZeTvsYq2rRg==",
        "typescript@5.9.3:",
        "integrity: sha512-jl1vZzPDinLr9eUt3J/t7V6FgNEw9QjvBPdysz9KfQDD41fQrC2Y4vKQdiaUpFT4bXlb1RHhLpp8wtm6M5TgSw==",
    ] {
        assert!(
            lock.contains(required),
            "TypeScript oracle lockfile must contain {required:?}"
        );
    }

    let provenance = read("tests/oracles/typescript/PROVENANCE.md");
    for required in ["Source commit:", "Source tree:", "SOURCE_MANIFEST.sha256"] {
        assert!(
            provenance.contains(required),
            "TypeScript oracle provenance must contain {required:?}"
        );
    }

    let source_manifest = read("tests/oracles/typescript/SOURCE_MANIFEST.sha256");
    assert_eq!(
        source_manifest.lines().count(),
        85,
        "TypeScript oracle source manifest must fix exactly 85 source/configuration/fixture paths"
    );

    for required in [
        "tests/oracles/typescript/src/cli.ts",
        "tests/oracles/typescript/examples/scalar.ck",
        "tests/oracles/typescript/bench/perf/fixtures/f64_kernels.ck",
        "tests/oracles/typescript/tests/fixtures/f64_edges.ck",
        "tests/oracles/typescript/SOURCE_MANIFEST.sha256",
    ] {
        assert!(repo_root().join(required).is_file(), "missing {required}");
    }
}

#[test]
fn daily_ci_should_gate_native_integration_and_all_release_hosts() {
    let workflow = read(".github/workflows/ci.yml");

    for required in [
        "native-integration:",
        "name: native integration",
        "uses: ./.github/actions/bootstrap-ckc-llvm",
        "cargo clippy --all-targets --all-features --locked -- -D warnings",
        "cargo test --all-features --locked",
        "bridge ownership under ASan and UBSan",
        "scripts/test-sanitized-ownership.sh",
        "cargo test --all-features --locked --test native artifacts",
        "scripts/audit-native-artifact",
        "scripts/audit-jit-memory",
        "native-hosts:",
        "name: native host (${{ matrix.target }})",
        "cargo test --all-features --locked --test native",
        "cargo test --all-features --locked --test native fact_audit_ -- --nocapture",
        "fact-audit-${{ matrix.name }}",
        "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02",
        "cargo test --all-features --locked --test cli",
        "RUSTFLAGS: -C target-feature=+crt-static",
        "scripts/audit-ckc-release.sh '${{ matrix.executable }}'",
        "scripts/audit-ckc-release.ps1 -Path '${{ matrix.executable }}'",
        "darwin-arm64",
        "darwin-x64",
        "linux-arm64",
        "linux-x64",
        "win32-arm64",
        "win32-x64",
        "performance:",
        "name: performance (${{ matrix.arch }})",
        "arch: x86-64",
        "arch: AArch64",
        "profile: oracle",
        "CKC_V011_RUNTIME_BUNDLE",
        "CKC_V010_RUNTIME_BUNDLE",
        "--baseline 0.10",
        "scripts/audit-performance-oracles.py",
        "cargo build --release --features native-toolchain --locked",
        "CKC_CANDIDATE_COMPILER",
        "--case proof",
        "--cpu baseline",
        "scripts/check-native-performance.py",
    ] {
        assert!(
            workflow.contains(required),
            "native CI contract must contain {required:?}"
        );
    }

    for forbidden in [
        "gh release upload",
        "publish-release:",
        "build-artifacts:",
        "tags:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "daily CI workflow must not publish releases: {forbidden:?}"
        );
    }
    assert_actions_are_commit_pinned(&workflow, "daily CI");
    assert_eq!(
        workflow.matches("- arch:").count(),
        2,
        "schema 7 requires exactly two stable performance architectures"
    );
    assert_eq!(
        workflow.matches("- name: darwin-").count()
            + workflow.matches("- name: linux-").count()
            + workflow.matches("- name: win32-").count(),
        6,
        "the six host matrix plus quality/native/two performance jobs forms ten required jobs"
    );
}

fn action_step<'a>(action: &'a str, name: &str) -> &'a str {
    let marker = format!("    - name: {name}\n");
    action
        .split_once(marker.as_str())
        .unwrap_or_else(|| panic!("missing composite action step {name:?}"))
        .1
        .split("\n    - name:")
        .next()
        .expect("step ends at the next composite action step")
}

#[test]
fn native_ci_windows_arm64_msvc_setup_should_be_scoped_and_hosted_safe() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let script = read("scripts/prepare-windows-arm64-msvc.ps1");
    let setup = action_step(&action, "Prepare the Windows ARM64 host toolchain");
    for required in [
        "if: runner.os == 'Windows' && inputs.target == 'aarch64-pc-windows-msvc'",
        "CKC_RUNNER_ENVIRONMENT: ${{ runner.environment }}",
        "run: ./scripts/prepare-windows-arm64-msvc.ps1",
    ] {
        assert!(
            setup.contains(required),
            "Windows ARM64 setup must require {required:?}"
        );
    }
    for required in [
        "$env:RUNNER_OS -ne 'Windows'",
        "$env:RUNNER_ARCH -ne 'ARM64'",
        "!$env:GITHUB_OUTPUT",
        "$toolset = '14.44.35207'",
        "VC/Tools/MSVC/$toolset",
        "bin/HostARM64/arm64",
        "Microsoft.VisualStudio.Component.VC.14.44.17.14.ATL",
        "Microsoft.VisualStudio.Component.VC.14.44.17.14.ATL.ARM64",
        "include/atlbase.h",
        "lib/arm64/atls.lib",
        "if ($env:CKC_RUNNER_ENVIRONMENT -ne 'github-hosted')",
        "if (!(Test-AtlComponents))",
        "$setup.ExitCode -notin @(0, 3010)",
        "Get-FileHash -Algorithm SHA256 -LiteralPath $PSCommandPath",
    ] {
        assert!(
            script.contains(required),
            "Windows ARM64 setup script must contain {required:?}"
        );
    }
    let hosted_guard = script
        .find("if ($env:CKC_RUNNER_ENVIRONMENT -ne 'github-hosted')")
        .expect("self-hosted runners fail before ATL installation");
    let installer = script.find("Start-Process").expect("hosted ATL installer");
    assert!(hosted_guard < installer);
    assert!(script.contains(
        "throw \"Install MSVC $toolset ATL headers and ARM64 libraries on this runner.\""
    ));
    assert!(script.contains(
        "if (!(Test-AtlComponents)) { throw 'Required v143 ATL headers and ARM64 library are missing' }"
    ));
    assert!(!script.contains("GITHUB_ENV"));
}

#[test]
fn native_ci_windows_arm64_toolset_and_script_digest_should_key_all_four_llvm_caches() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let script = read("scripts/prepare-windows-arm64-msvc.ps1");
    let keys = action
        .lines()
        .filter(|line| line.trim_start().starts_with("key: ckc-llvm-v3-"))
        .collect::<Vec<_>>();
    assert_eq!(
        keys.len(),
        4,
        "release and oracle each restore and save one cache"
    );
    for key in &keys {
        assert!(key.contains("${{ steps.layout.outputs.recipe-digest }}"));
        assert!(key.contains("${{ steps.arm64-msvc.outputs.cache-suffix }}"));
    }
    assert_eq!(
        keys.iter().filter(|key| key.contains("-release-")).count(),
        2
    );
    assert_eq!(
        keys.iter().filter(|key| key.contains("-oracle-")).count(),
        2
    );
    assert!(script.contains("toolset=$toolset"));
    assert!(script.contains("program-path=$programs"));
    assert!(script.contains("cache-suffix=-msvc-$toolset-cmake-hostarm64-$recipe"));
    assert!(script.contains("Get-FileHash -Algorithm SHA256 -LiteralPath $PSCommandPath"));
}

#[test]
fn native_ci_and_distribution_builds_should_share_arm64_bootstrap() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let ci = read(".github/workflows/ci.yml");
    let release = read(".github/workflows/native-release.yml");
    assert!(
        ci.matches("uses: ./.github/actions/bootstrap-ckc-llvm")
            .count()
            >= 2
    );
    assert!(
        release
            .matches("uses: ./.github/actions/bootstrap-ckc-llvm")
            .count()
            >= 2
    );
    assert!(ci.contains("runner: windows-11-arm"));
    assert!(ci.contains("target: aarch64-pc-windows-msvc"));
    assert!(release.contains("runner: windows-11-arm"));
    assert!(release.contains("aarch64-pc-windows-msvc"));
    assert!(!ci.contains("VCToolsVersion:"));
    assert!(!ci.contains("CMAKE_PROGRAM_PATH:"));
    assert!(!release.contains("VCToolsVersion:"));
    assert!(!release.contains("CMAKE_PROGRAM_PATH:"));

    let llvm = action_step(&action, "Build pinned LLVM on Windows");
    let clang = action_step(&action, "Build pinned Clang oracle on Windows");
    for (step, profile) in [(&llvm, "release"), (&clang, "oracle")] {
        assert!(step.contains("if: runner.os == 'Windows'"));
        assert!(step.contains(&format!("-Profile {profile}")));
        assert!(step.contains("steps.arm64-msvc.outputs.toolset || env.VCToolsVersion"));
        assert!(step.contains("steps.arm64-msvc.outputs.program-path || env.CMAKE_PROGRAM_PATH"));
    }
    assert_eq!(action.matches("VCToolsVersion:").count(), 2);
    assert_eq!(action.matches("CMAKE_PROGRAM_PATH:").count(), 2);
}

#[test]
fn windows_arm64_bridge_should_use_the_llvm_toolset_even_on_a_cache_hit() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let setup = read("scripts/prepare-windows-arm64-msvc.ps1");
    let step = action_step(&action, "Select MSVC for the Windows ARM64 Native bridge");
    let version = "14.44.35207";
    assert!(setup.contains(&format!("$toolset = '{version}'")));
    assert!(step.lines().any(|line| line.trim()
        == "if: runner.os == 'Windows' && inputs.target == 'aarch64-pc-windows-msvc'"));
    assert!(step.contains(&format!(r#""VCToolsVersion={version}" >> $env:GITHUB_ENV"#)));
    assert!(!step.contains("CMAKE_PROGRAM_PATH"));
    assert_eq!(action.matches("VCToolsVersion=").count(), 1);
}

#[test]
fn native_host_ci_should_preserve_parallel_failures_before_darwin_diagnostics() {
    let workflow = read(".github/workflows/ci.yml");
    let suite = workflow
        .split("      - name: Run required native suite\n")
        .nth(1)
        .expect("native hosts must name the required suite")
        .split("      - name:")
        .next()
        .expect("required native suite step");
    assert!(suite.contains("id: native-suite"));
    assert!(suite.contains("RUST_BACKTRACE: 1"));
    assert!(suite.contains("cargo test --all-features --locked --test native -- --nocapture"));
    assert!(!suite.contains("continue-on-error"));
    assert!(!suite.contains("--test-threads"));

    let diagnostic = workflow
        .split("      - name: Diagnose failed Darwin native suite\n")
        .nth(1)
        .expect("failed Darwin suites need crash diagnostics")
        .split("      - name:")
        .next()
        .expect("Darwin diagnostic step");
    assert!(diagnostic.contains(
        "if: failure() && runner.os == 'macOS' && steps.native-suite.outcome == 'failure'"
    ));
    assert!(diagnostic.contains("timeout-minutes: 15"));
    assert!(
        diagnostic.contains("bash scripts/diagnose-native-darwin.sh target/native-diagnostics")
    );
    assert!(workflow.contains("name: native-diagnostics-${{ matrix.name }}"));
    assert!(workflow.contains("path: target/native-diagnostics"));
}

#[test]
fn native_ci_should_replay_windows_cases_only_after_the_required_suite_fails() {
    let workflow = read(".github/workflows/ci.yml");
    let (before, after) = workflow
        .split_once("      - name: Diagnose failed Windows native suite\n")
        .expect("Windows failure diagnostics");
    assert!(before.contains("id: native-suite"));
    let step = after.split("\n      - ").next().unwrap();
    assert!(step.contains(
        "if: failure() && runner.os == 'Windows' && steps.native-suite.outcome == 'failure'"
    ));
    assert!(step.contains("shell: bash"));
    assert!(step.contains("timeout-minutes: 15"));
    assert!(step.contains(
        "run: pwsh -NoProfile -NonInteractive -File ./scripts/diagnose-native-windows.ps1"
    ));
    assert_eq!(workflow.matches("diagnose-native-windows.ps1").count(), 1);

    let script = read("scripts/diagnose-native-windows.ps1");
    for required in [
        "--locked",
        "--all-features",
        "--no-run",
        "--message-format=json",
        "compiler-artifact",
        "--list",
        "--exact",
        "--test-threads=1",
        "--nocapture",
        "$LASTEXITCODE",
    ] {
        assert!(script.contains(required), "Windows replay needs {required}");
    }
}

#[test]
fn darwin_crash_diagnostics_should_capture_serial_and_parallel_backtraces() {
    let script = read("scripts/diagnose-native-darwin.sh");
    for required in [
        "--message-format=json",
        ".target.name == \"native\"",
        "--one-line-on-crash 'thread backtrace all'",
        "settings set target.disable-aslr false",
        "--test-threads=1 --nocapture",
        "replay parallel --nocapture",
        "DiagnosticReports",
        "native-*.ips",
        "program-*.ips",
    ] {
        assert!(
            script.contains(required),
            "crash diagnostics must include {required:?}"
        );
    }
}

#[test]
fn performance_ci_should_select_a_case_from_the_benchmark_manifest() {
    let workflow = read(".github/workflows/ci.yml");
    let cases = read("benches/cases/native-cases.tsv");
    let known = cases
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split('\t').next())
        .collect::<Vec<_>>();

    let mut selected = Vec::new();
    for line in workflow.lines().filter(|line| line.contains("cargo bench")) {
        let words = line.split_whitespace().collect::<Vec<_>>();
        if let Some(index) = words.iter().position(|word| *word == "--case") {
            selected.push(*words.get(index + 1).expect("--case value"));
        }
    }
    assert!(
        !selected.is_empty(),
        "performance CI must select a benchmark case"
    );
    for name in selected {
        assert!(
            known.contains(&name),
            "performance CI selected unknown benchmark case {name:?}"
        );
    }

    let preserve = workflow
        .find("cp target/ckc-perf/results.json target/ckc-perf/results-baseline.json")
        .expect("performance CI must preserve its raw report");
    let gate = workflow
        .find("python3 scripts/check-native-performance.py target/ckc-perf/results-baseline.json")
        .expect("performance CI must run the strict checker");
    assert!(
        preserve < gate,
        "performance CI must preserve raw evidence before a failing gate"
    );
}

#[test]
fn native_bootstrap_action_should_pin_and_cache_the_manifest_source() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let validation = read("scripts/validate-llvm-prefix.ps1");
    let bootstrap = format!("{action}\n{validation}");

    for required in [
        "native/llvm/manifest.toml",
        "native/runtime/**/*.c",
        "native/runtime/**/*.h",
        "native/runtime/**/*.S",
        "native/runtime/**/*.def",
        "native/runtime/**/*.tbd",
        "native/profile_runtime/**/*.c",
        "native/profile_runtime/**/*.h",
        "native/profile_runtime/provenance.toml",
        "native/dispatch_runtime/**/*.c",
        "native/dispatch_runtime/**/*.h",
        "native/dispatch_runtime/provenance.toml",
        "recipe-digest",
        "ckc-llvm-v3-",
        "llvm-project-22.1.8.src.tar.xz",
        "922f1817a0df7b1489272d18134ee0087a8b068828f87ac63b9861b1a9965888",
        "actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830",
        "actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830",
        "Save manifest-addressed LLVM prefix",
        "Save manifest-addressed Clang oracle prefix",
        "scripts/bootstrap-llvm.sh",
        "scripts/bootstrap-llvm.ps1",
        "cache-hit",
        "CKC_LLVM_PREFIX",
        "CKC_CLANG_ORACLE",
        "llvm-build.toml",
        "LLVMDTLTO",
        "llvm-config",
    ] {
        assert!(
            bootstrap.contains(required),
            "native bootstrap action must contain {required:?}"
        );
    }
    assert_eq!(
        action.matches("actions/cache/restore@").count(),
        2,
        "release and oracle prefixes must use restore-only cache actions"
    );
    assert_eq!(
        action.matches("actions/cache/save@").count(),
        2,
        "release and oracle prefixes must be saved explicitly"
    );
    assert!(
        !action.contains("uses: actions/cache@"),
        "explicit cache saves must not be paired with a duplicate post-job cache action"
    );
    let validation = action
        .find("- name: Validate cached or built prefix")
        .expect("native bootstrap action must validate prefixes");
    let release_save = action
        .find("- name: Save manifest-addressed LLVM prefix")
        .expect("native bootstrap action must save the release prefix");
    let oracle_save = action
        .find("- name: Save manifest-addressed Clang oracle prefix")
        .expect("native bootstrap action must save the oracle prefix");
    assert!(
        validation < release_save && validation < oracle_save,
        "prefix caches must be saved only after manifest and object validation"
    );
    assert_actions_are_commit_pinned(&action, "native bootstrap");
}

#[test]
fn registered_release_workflow_should_dispatch_feature_candidate_ci_without_publishing() {
    let workflow = read(".github/workflows/native-release.yml");

    for required in [
        "candidate_ci:",
        "Run the feature-branch candidate CI without publishing",
        "if: inputs.candidate_ci == true",
        "uses: ./.github/workflows/ci.yml",
        "inputs.candidate_ci != true",
    ] {
        assert!(
            workflow.contains(required),
            "registered CI dispatcher must contain {required:?}"
        );
    }

    for forbidden in ["capture_v010_baselines", "capture-v010-baselines"] {
        assert!(
            !workflow.contains(forbidden),
            "registered CI dispatcher must not retain temporary baseline capture input {forbidden:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_prefix_validation_should_check_object_hashes_before_caching() {
    use sha2::{Digest, Sha256};
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let script = repo_root().join("scripts/validate-llvm-prefix.ps1");
    assert!(
        script.is_file(),
        "cache validation must independently verify runtime bytes"
    );
    let root = super::support::temp::temp_dir("ckc-prefix-validation");
    for dir in ["bin", "lib", "share/ckc/runtime"] {
        fs::create_dir_all(root.join(dir)).expect("create mock prefix");
    }
    let config = root.join("bin/llvm-config");
    fs::write(&config, "#!/bin/sh\nprintf '22.1.8\\n'\n").expect("write llvm-config double");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).expect("make executable");
    fs::write(root.join("lib/libLLVMDTLTO.a"), b"archive").expect("write library");
    let objects = [
        "runtime.o",
        "format_int.o",
        "format_float.o",
        "ryu.o",
        "platform.o",
    ];
    for name in objects {
        fs::write(root.join("share/ckc/runtime").join(name), b"object").expect("write object");
    }
    let hash = format!("{:x}", Sha256::digest(b"object"));
    let names = objects.map(|name| format!("\"{name}\"")).join(", ");
    let hashes = vec![format!("\"{hash}\""); 5].join(", ");
    let manifest = format!(
        "schema = 1\nversion = \"22.1.8\"\ntarget = \"aarch64-apple-darwin\"\nprofile = \"release\"\nsource_sha256 = \"922f1817a0df7b1489272d18134ee0087a8b068828f87ac63b9861b1a9965888\"\nstatic_only = true\nstatic_libraries = [\"LLVMDTLTO\"]\nruntime_objects = [{names}]\nruntime_sha256 = [{hashes}]\n"
    );
    fs::write(root.join("share/ckc/llvm-build.toml"), &manifest).expect("write manifest");
    let run = |target: &str| {
        Command::new("pwsh")
            .args(["-NoLogo", "-NoProfile", "-File"])
            .arg(&script)
            .arg("-Prefix")
            .arg(&root)
            .args(["-Target", target, "-Profile", "release"])
            .output()
            .expect("run cross-platform prefix verifier")
    };
    let valid = run("aarch64-apple-darwin");
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
    fs::write(root.join("share/ckc/runtime/platform.o"), b"tampered").expect("corrupt object");
    let corrupt = run("aarch64-apple-darwin");
    assert!(!corrupt.status.success());
    assert!(String::from_utf8_lossy(&corrupt.stderr).contains("runtime object hash mismatch"));
    fs::write(root.join("share/ckc/runtime/platform.o"), b"object").expect("restore object");
    fs::write(
        root.join("share/ckc/llvm-build.toml"),
        manifest.replace("platform.o", "../platform.o"),
    )
    .expect("inject traversal");
    assert!(!run("aarch64-apple-darwin").status.success());
    for invalid in [
        format!("{manifest}version = \"22.1.8\"\n"),
        manifest.replace("version =", "VERSION ="),
        manifest.replace(
            "static_only = true",
            "# static_only = true\nstatic_only = false",
        ),
    ] {
        fs::write(root.join("share/ckc/llvm-build.toml"), invalid).expect("corrupt manifest");
        assert!(!run("aarch64-apple-darwin").status.success());
    }
    fs::copy(&config, root.join("bin/llvm-config.exe")).expect("copy Windows config double");
    for library in [
        "lldCOFF",
        "lldCommon",
        "LLVMDTLTO",
        "LLVMLibDriver",
        "LLVMWindowsManifest",
    ] {
        fs::write(root.join(format!("lib/{library}.lib")), b"archive")
            .expect("write library double");
    }
    // This test owns only manifest/hash/path/DLL checks. Native static_prefix tests use
    // real COFF bytes and real llvm-readobj to prove CRT acceptance and rejection.
    let readobj = root.join("bin/llvm-readobj.exe");
    fs::write(&readobj, "#!/bin/sh\nif [ \"$1\" = --version ]; then\n  printf 'LLVM version 22.1.8\\n'\nelse\n  printf 'Directive(s): /DEFAULTLIB:libcmt\\n'\nfi\n").unwrap();
    fs::set_permissions(&readobj, fs::Permissions::from_mode(0o755)).unwrap();
    for name in objects {
        fs::write(
            root.join("share/ckc/runtime")
                .join(name.replace(".o", ".obj")),
            b"object",
        )
        .expect("write COFF object double");
    }
    fs::write(root.join("share/ckc/runtime/kernel32.lib"), b"object")
        .expect("write import library");
    let windows_manifest = format!(
        "{}msvc_runtime_library = \"MultiThreaded\"\nruntime_platform_import = \"kernel32.lib\"\nruntime_platform_import_sha256 = \"{hash}\"\n",
        manifest
            .replace("aarch64-apple-darwin", "aarch64-pc-windows-msvc")
            .replace("static_libraries = [\"LLVMDTLTO\"]", "static_libraries = [\"lldCOFF\", \"lldCommon\", \"LLVMDTLTO\", \"LLVMLibDriver\", \"LLVMWindowsManifest\"]")
            .replace(".o\"", ".obj\"")
    );
    fs::write(root.join("share/ckc/llvm-build.toml"), &windows_manifest)
        .expect("write MSVC manifest");
    let windows = run("aarch64-pc-windows-msvc");
    assert!(
        windows.status.success(),
        "{}",
        String::from_utf8_lossy(&windows.stderr)
    );
    for directory in ["bin", "lib"] {
        let dll = root.join(directory).join("LLVM-C.dll");
        fs::write(&dll, b"synthetic LLVM DLL marker, never loaded").expect("inject DLL");
        let shared = run("aarch64-pc-windows-msvc");
        assert!(
            !shared.status.success(),
            "cache verifier must reject {directory}/LLVM-C.dll"
        );
        assert!(
            String::from_utf8_lossy(&shared.stderr)
                .contains("shared LLVM library in static prefix")
        );
        fs::remove_file(dll).expect("remove owned test marker");
        assert!(run("aarch64-pc-windows-msvc").status.success());
    }
    let jit_support_path = root.join("share/ckc/runtime/jit_image_base.obj");
    fs::write(&jit_support_path, b"jit image base support").expect("write JIT support double");
    let jit_support_hash = format!("{:x}", Sha256::digest(b"jit image base support"));
    let x64_manifest = format!(
        "{}runtime_jit_support = \"jit_image_base.obj\"\nruntime_jit_support_sha256 = \"{jit_support_hash}\"\n",
        windows_manifest.replace("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc")
    );
    fs::write(root.join("share/ckc/llvm-build.toml"), &x64_manifest)
        .expect("write x64 MSVC manifest");
    assert!(run("x86_64-pc-windows-msvc").status.success());
    fs::write(&jit_support_path, b"tampered").expect("corrupt JIT support");
    let corrupt_jit = run("x86_64-pc-windows-msvc");
    assert!(!corrupt_jit.status.success());
    assert!(
        String::from_utf8_lossy(&corrupt_jit.stderr).contains("runtime JIT support hash mismatch")
    );
    fs::write(&jit_support_path, b"jit image base support").expect("restore JIT support");
    fs::write(
        root.join("share/ckc/llvm-build.toml"),
        x64_manifest.replace("runtime_jit_support =", "runtime_jit_support_missing ="),
    )
    .expect("remove x64 JIT support field");
    assert!(!run("x86_64-pc-windows-msvc").status.success());
    fs::write(
        root.join("share/ckc/llvm-build.toml"),
        x64_manifest.replace("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"),
    )
    .expect("inject x64 JIT support into ARM manifest");
    assert!(!run("aarch64-pc-windows-msvc").status.success());
    fs::write(root.join("share/ckc/llvm-build.toml"), &windows_manifest)
        .expect("restore ARM MSVC manifest");
    fs::write(root.join("share/ckc/runtime/kernel32.lib"), b"tampered").expect("corrupt import");
    let import = run("aarch64-pc-windows-msvc");
    assert!(!import.status.success());
    assert!(String::from_utf8_lossy(&import.stderr).contains("runtime import hash mismatch"));
    fs::remove_dir_all(root).expect("remove mock prefix");
}

#[test]
fn native_bootstrap_should_save_verified_release_before_building_oracle() {
    let action = read(".github/actions/bootstrap-ckc-llvm/action.yml");
    let save = action
        .find("- name: Save manifest-addressed LLVM prefix")
        .expect("release save");
    let oracle = action
        .find("- name: Build pinned Clang oracle on Unix")
        .expect("oracle build");
    assert!(
        save < oracle,
        "completed release prefix must survive a later oracle build failure"
    );
}

#[test]
fn performance_ci_failures_should_keep_same_worker_replay_diagnostics_without_bypassing_the_gate() {
    let workflow = read(".github/workflows/ci.yml");
    let performance = workflow
        .split("  performance:")
        .nth(1)
        .expect("performance job");
    assert!(performance.contains("id: performance-gate"));
    assert!(workflow.contains("performance_diagnostics:"));
    assert!(performance.contains("inputs.performance_diagnostics == true"));
    assert!(performance.contains("if: always() && (steps.performance-gate.outcome == 'failure' || inputs.performance_diagnostics == true)"));
    for archived_baseline in [
        "benches/baselines/sources/v0_10.tar.gz",
        "benches/baselines/sources/v0_11.tar.gz",
        "benches/baselines/sources/v0_12.tar.gz",
    ] {
        assert!(
            repo_root().join(archived_baseline).is_file(),
            "public product source archive is missing: {archived_baseline}"
        );
    }
    assert!(performance.contains("CKC_V012_RUNTIME_BUNDLE:"));
    assert!(performance.contains("CKC_V011_RUNTIME_BUNDLE:"));
    assert!(performance.contains("CKC_V010_RUNTIME_BUNDLE:"));
    let prepare = performance
        .find("python3 scripts/prepare-performance-replay.py")
        .expect("prepare fixed compiler before timing");
    assert!(
        !performance.contains("fetch-depth: 0"),
        "performance replay must not require old repository history"
    );
    let timing = performance
        .find("cargo bench --features native-toolchain")
        .unwrap();
    assert!(prepare < timing);
    assert!(performance.contains("target/performance-runtime-replay-v011/ckc-v011"));
    assert!(performance.contains("target/performance-runtime-replay-v011/replay.tsv"));
    assert!(performance.contains("target/performance-runtime-replay-v011/preparation.log"));
    assert!(performance.contains("target/performance-runtime-replay-v011/*.so"));
    assert!(performance.contains("target/performance-runtime-replay/ckc-v010"));
    assert!(performance.contains("target/performance-runtime-replay/replay.tsv"));
    assert!(performance.contains("target/performance-runtime-replay/preparation.log"));
    assert!(performance.contains("target/performance-runtime-replay/*.so"));
    assert!(performance.contains("target/ckc-perf/"));
    assert!(!performance.contains("performance-v010-diagnostic"));
    assert!(performance.contains("bash scripts/diagnose-native-performance.sh"));
    assert!(!performance.contains("continue-on-error: true"));
    let script = read("scripts/diagnose-native-performance.sh");
    for required in [
        "lscpu --json",
        "sha256sum",
        "CKC_V012_RUNTIME_BUNDLE",
        "CKC_V011_RUNTIME_BUNDLE",
        "CKC_V010_RUNTIME_BUNDLE",
        "measuredArtifacts",
        "runtimeReplayV011",
        "runtimeReplayV010",
        "replayV011Native",
        "replayV010Native",
        ": > \"$diagnostic_out/whole-library-sha256.txt\"",
        "objdump",
        "v0.13-results.json",
        "schema8-files.tsv",
        "v012-replay-sha256.txt",
    ] {
        assert!(
            script.contains(required),
            "performance diagnostics must contain {required}"
        );
    }
    assert!(
        !script.contains("check-native-performance.py"),
        "diagnostics must not replace the required gate"
    );
    assert!(
        !script.contains("report[\"runtimeReplay\"]"),
        "schema 7 diagnostics must not read the removed schema 6 replay field"
    );
    for forbidden in [
        "cargo bench",
        "cargo build",
        "git apply",
        "objcopy",
        "--dump-section",
    ] {
        assert!(
            !script.contains(forbidden),
            "diagnostic must inspect the actual measured files: {forbidden}"
        );
    }
}

#[test]
fn ci_should_execute_the_exact_v013_schema_eight_candidate_contract() {
    let workflow = read(".github/workflows/ci.yml");
    let quality = workflow
        .split("  native-integration:")
        .next()
        .expect("quality job");
    for required in [
        "cargo test --locked --test performance -- --nocapture",
        "python3 -B -m unittest discover -s tests/performance -p '*_test.py'",
        "cargo test --locked --test contracts ci_ -- --nocapture",
        "cargo test --release --locked --lib verifier_cache_",
        "docs/project/release-checklist.md",
    ] {
        assert!(quality.contains(required), "quality must own {required:?}");
    }

    let integration = workflow
        .split("  native-integration:")
        .nth(1)
        .expect("native integration job")
        .split("  native-hosts:")
        .next()
        .expect("native integration boundary");
    for required in [
        "profile_generation_",
        "profile_merge_",
        "pgo_build_use_should_train_validate_and_commit_profile_and_artifact_together",
        "target/native-acceptance/v0.13-final",
    ] {
        assert!(
            integration.contains(required),
            "native integration must execute {required:?}"
        );
    }

    let hosts = workflow
        .split("  native-hosts:")
        .nth(1)
        .expect("native host matrix")
        .split("  performance:")
        .next()
        .expect("native host boundary");
    for required in [
        "variant_feature_target_profiles_should_be_explicit_and_contained",
        "multiversion_dispatch_",
        "multiversion_artifact_",
        "capability-${{ matrix.name }}",
    ] {
        assert!(
            hosts.contains(required),
            "native hosts must own {required:?}"
        );
    }

    let performance = workflow
        .split("  performance:")
        .nth(1)
        .expect("performance job");
    for required in [
        "CKC_V012_RUNTIME_BUNDLE:",
        "--baseline 0.12",
        "scripts/audit-performance-oracles.py --pgo",
        "target/ckc-perf/results-baseline.json",
        "python3 scripts/check-native-performance.py target/ckc-perf/results-baseline.json",
        "--bench pgo_perf -- --task collect --out target/ckc-perf/v0.13-results.json",
        "python3 scripts/check-native-performance.py target/ckc-perf/v0.13-results.json",
        "target/performance-runtime-replay-v012/ckc-v012",
        "target/performance-runtime-replay-v012/ckc-v012-distribution.tar.gz",
    ] {
        assert!(
            performance.contains(required),
            "performance workers must own {required:?}"
        );
    }
    let schema7 = performance
        .find("python3 scripts/check-native-performance.py target/ckc-perf/results-baseline.json")
        .expect("cumulative schema-7 gate");
    let schema8 = performance
        .find("--bench pgo_perf -- --task collect --out target/ckc-perf/v0.13-results.json")
        .expect("schema-8 producer");
    assert!(
        schema7 < schema8,
        "schema 7 must pass before schema 8 starts"
    );
}

#[test]
fn performance_ci_should_pin_the_full_gate_before_collecting_samples() {
    let workflow = read(".github/workflows/ci.yml");
    let gate = workflow
        .split_once("        id: performance-gate\n")
        .expect("performance gate")
        .1
        .split("\n      - name:")
        .next()
        .unwrap();
    let mut rest = gate;
    for required in [
        "min(os.sched_getaffinity(0))",
        r#"taskset --pid --cpu-list "$cpu" "$$""#,
        "os.sched_getaffinity(0) != {cpu}",
        "--bench ckc_perf -- --case proof --task check --cpu baseline",
        "check-native-performance.py target/ckc-perf/results-baseline.json",
        "--bench pgo_perf -- --task collect",
        "check-native-performance.py target/ckc-perf/v0.13-results.json",
    ] {
        rest = rest
            .split_once(required)
            .unwrap_or_else(|| panic!("missing or out-of-order gate operation {required:?}"))
            .1;
    }
    assert_eq!(gate.matches("taskset ").count(), 1);
    assert_eq!(gate.matches("cargo bench ").count(), 2);
    assert!(!gate.contains("continue-on-error"));
}
