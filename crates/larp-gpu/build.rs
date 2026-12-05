//! Compiles D3D12 Memory Allocator and the layer's two C functions over it (`d3d12ma/`), for
//! `src/texheap.rs`. Only a Windows target has D3D12.
//!
//! Also compiles the HDR present pass (`src/hdr/composite.hlsl`, for `src/hdr.rs`) with dxc into
//! `OUT_DIR`: the one `DXC` names, else `dxc` on the path. Without a compiler the files are
//! written empty and the layer presents in SDR (said at build and at run time).

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=d3d12ma");
    hdr();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .include("d3d12ma")
        .file("d3d12ma/D3D12MemAlloc.cpp")
        .file("d3d12ma/shim.cpp")
        .warnings(false)
        .compile("larp_d3d12ma");
}

/// `hdr_vs.dxil` and `hdr_ps.dxil` in `OUT_DIR`.
fn hdr() {
    println!("cargo:rerun-if-changed=src/hdr");
    println!("cargo:rerun-if-env-changed=DXC");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let dxc = std::env::var_os("DXC").filter(|d| !d.is_empty()).unwrap_or_else(|| "dxc".into());
    let source = Path::new("src/hdr/composite.hlsl");
    let mut failed = None;
    for (name, profile, entry) in [("hdr_vs.dxil", "vs_6_0", "corner"), ("hdr_ps.dxil", "ps_6_0", "composite")] {
        let to = out.join(name);
        let run = Command::new(&dxc)
            .args(["-nologo", "-T", profile, "-E", entry, "-HV", "2021", "-O3", "-Qstrip_reflect"])
            .arg(source)
            .arg("-Fo")
            .arg(&to)
            .output();
        match run {
            Ok(run) if run.status.success() => {}
            Ok(run) => {
                // A source that does not compile is a fault of ours, not of the host.
                panic!("{}:\n{}", source.display(), String::from_utf8_lossy(&run.stderr));
            }
            Err(e) => {
                failed = Some(format!("dxc ({}) did not start: {e}", Path::new(&dxc).display()));
                std::fs::write(&to, []).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
            }
        }
    }
    if let Some(why) = failed {
        println!("cargo:warning=HDR present pass not compiled ({why}); the layer will present in SDR. Name the compiler in DXC.");
    }
}
