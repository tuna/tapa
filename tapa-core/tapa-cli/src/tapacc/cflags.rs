//! CFLAGS/LDFLAGS construction for compiling TAPA programs.
//!
//! Builds the TAPA include cascade shared by `tapa g++` and `tapacc`,
//! resolves the local Vitis HLS vendor includes, probes the macOS
//! sysroot, and lists the link flags for the static runtime.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::tapacc::discover::{find_resource, search_anchor, Resource};

/// Base TAPA include flags plus warning suppressions. Order is
/// significant so vendor headers cascade correctly through `tapacc`.
pub fn get_tapa_cflags() -> Vec<String> {
    // A package installed at the system root can share the C library's
    // directory, including through a symlink. Keep it after C++ wrappers
    // so that #include_next in <cstdlib> can still find <stdlib.h>.
    base_cflags(Path::new("/usr/include").canonicalize().ok().as_deref())
}

fn base_cflags(native: Option<&Path>) -> Vec<String> {
    let mut flags = Vec::new();
    let lib = find_resource(Resource::TAPA_INCLUDE);
    if let Some(lib) = lib.filter(|dir| dir.join("tapa.h").exists()) {
        let extra = [
            Resource::FPGA_RUNTIME_INCLUDE,
            Resource::TAPA_EXTRA_RUNTIME_INCLUDE,
        ];
        for dir in std::iter::once(lib).chain(extra.into_iter().filter_map(find_resource)) {
            let flag = if native.is_some() && dir.canonicalize().ok().as_deref() == native {
                "-idirafter"
            } else {
                "-isystem"
            };
            let include = format!("{flag}{}", dir.display());
            if !flags.contains(&include) {
                flags.push(include);
            }
        }
    }

    flags.extend(
        [
            "-Wno-attributes",
            "-Wno-unknown-pragmas",
            "-Wno-unused-label",
            "-D__builtin_FILE()=__FILE__",
            "-D__builtin_LINE()=__LINE__",
        ]
        .iter()
        .map(ToString::to_string),
    );

    flags
}

/// Local tools share the vendor headers. Only tapacc and local Vitis
/// HLS use the vendor's GCC headers in place of the host's on Linux.
fn local_cflags(vendor_gcc: bool) -> Vec<String> {
    let mut flags = get_tapa_cflags();
    let Some(root) = crate::util::vendor_hls_root() else {
        return flags;
    };
    flags.push(format!("-isystem{}", root.join("include").display()));
    if vendor_gcc {
        flags.insert(0, "-nostdinc++".into());
        if let Some(cpp) = vendor_cpp_include(&root) {
            let arch = ["x86_64-pc-linux-gnu", "x86_64-linux-gnu"]
                .into_iter()
                .map(|triple| cpp.join(triple))
                .find(|p| p.exists());
            for dir in std::iter::once(cpp).chain(arch) {
                flags.push(format!("-isystem{}", dir.display()));
            }
        }
    }
    flags
}

pub fn get_tapacc_cflags() -> Vec<String> {
    local_cflags(cfg!(target_os = "linux"))
}

pub(crate) fn get_gcc_cflags() -> Vec<String> {
    local_cflags(false)
}

/// Remote HLS supplies its vendor headers and native include directory.
pub(crate) fn hls_cflags(remote: bool) -> Vec<String> {
    let mut flags = if remote {
        base_cflags(None)
    } else {
        get_tapacc_cflags()
    };
    if remote && cfg!(target_os = "macos") {
        flags.push(
            "-D__assert_rtn(func,file,line,expr)=__assert_fail(expr,file,line,func)".to_string(),
        );
    }
    flags.push("-DTAPA_TARGET_DEVICE_".to_string());
    flags.push("-DTAPA_TARGET_XILINX_HLS_".to_string());
    // A standalone compiler may find gflags without locating tapa.h.
    if let Some(path) = find_resource(Resource::TAPA_EXTRA_RUNTIME_INCLUDE) {
        if !flags.contains(&format!("-isystem{}", path.display())) {
            flags.push(format!("-I{}", path.display()));
        }
    }
    flags
}

/// CFLAGS for compiling C++ with the system clang/llvm: `-isysroot`
/// from `xcrun --show-sdk-path` on macOS plus
/// `-idirafter <tapa-system-include>` if available.
pub fn get_system_cflags() -> Vec<String> {
    let mut flags = macos_sysroot_flags();
    if let Some(p) = find_resource(Resource::TAPA_SYSTEM_INCLUDE) {
        flags.push(format!("-idirafter{}", p.display()));
    }
    flags
}

/// LDFLAGS for linking TAPA programs.
///
/// Derives `-L` and
/// `-Wl,-rpath` from `find_resource(Resource::FPGA_RUNTIME_LIB)` /
/// `find_resource(Resource::TAPA_LIB)`, plus every external library
/// directory the Bazel runfiles tree provides (gflags, glog, boost).
/// Without the runfiles dirs, links from
/// the `bazel run //tapa-core:tapa -- g++` wrapper would fail to resolve
/// `-lgflags`, `-lglog`, etc.
pub fn get_tapa_ldflags() -> Vec<String> {
    use std::collections::BTreeSet;
    let libs: BTreeSet<_> = [Resource::FPGA_RUNTIME_LIB, Resource::TAPA_LIB]
        .into_iter()
        .filter_map(find_resource)
        .chain(find_external_lib_in_runfiles())
        .collect();
    let mut out = Vec::new();
    for prefix in ["-Wl,-rpath,", "-L"] {
        for lib in &libs {
            out.push(format!("{prefix}{}", lib.display()));
        }
    }
    // `-lfrt` resolves to the static libfrt.a, whose native dependencies are
    // not carried transitively and must be listed explicitly, after `-lfrt`
    // (see `rustc --print native-static-libs` for the `frt` crate).
    //
    // No XRT library is listed: frt dlopens `libxrt_coreutil` when a design
    // is first run on hardware, so no XRT symbol is referenced at link time.
    // Requiring it here would break `tapa g++` for pure software simulation,
    // which the docs promise needs nothing but a C++ compiler.
    let mut names = vec!["tapa", "frt", "context", "glog", "gflags", "stdc++fs"];
    if cfg!(target_os = "macos") {
        names.push("iconv");
    } else {
        names.extend(["pthread", "dl", "rt", "m"]);
    }
    for name in names {
        out.push(format!("-l{name}"));
    }
    out
}

/// External library directories in the closest Bazel runfiles tree.
fn find_external_lib_in_runfiles() -> Vec<PathBuf> {
    let Some(root) = search_anchor()
        .ancestors()
        .map(|dir| dir.join("tapa.runfiles"))
        .find(|dir| dir.is_dir())
    else {
        return Vec::new();
    };
    [
        "gflags+",
        "glog+",
        "rules_boost++non_module_dependencies+boost",
    ]
    .map(|leaf| root.join(leaf))
    .into_iter()
    .filter(|p| p.exists())
    .collect()
}

fn vendor_cpp_include(hls_root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(hls_root.join("tps/lnx64")).ok()?;
    let versions = entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let version = semver::Version::parse(name.to_str()?.strip_prefix("gcc-")?).ok()?;
        Some((version, entry.path()))
    });
    let (latest, dir) = versions.max_by(|a, b| a.0.cmp(&b.0))?;
    let cpp = dir.join("include/c++").join(latest.to_string());
    cpp.exists().then_some(cpp)
}

fn macos_sysroot_flags() -> Vec<String> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let Ok(out) = Command::new("xcrun").args(["--show-sdk-path"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() {
        Vec::new()
    } else {
        vec!["-isysroot".to_string(), path]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tapa_ldflags_link_the_static_runtime_without_xrt() {
        let flags = get_tapa_ldflags();
        // frt dlopens XRT on first hardware use; linking it would make
        // software simulation need an XRT install, which the docs promise
        // it does not.
        assert!(
            !flags.contains(&"-lxrt_coreutil".to_string()),
            "`tapa g++` must not link XRT"
        );
        for kept in [
            "-ltapa",
            // Static libfrt.a (no shared libfrt.so).
            "-lfrt",
            "-lcontext",
            "-lglog",
            "-lgflags",
            "-lstdc++fs",
        ] {
            assert!(
                flags.contains(&kept.to_string()),
                "missing linker flag {kept}"
            );
        }
        // The remaining native FRT deps differ by host platform.
        let platform_libs: &[&str] = if cfg!(target_os = "macos") {
            &["-liconv"]
        } else {
            &["-lpthread", "-ldl", "-lrt", "-lm"]
        };
        for platform_lib in platform_libs {
            assert!(
                flags.contains(&(*platform_lib).to_string()),
                "missing platform linker flag {platform_lib}"
            );
        }
    }
}
