//! Compiles shaders/*.comp to SPIR-V with glslc (Vulkan SDK) into OUT_DIR.
use std::path::PathBuf;
use std::process::Command;

fn glslc() -> PathBuf {
    if let Ok(sdk) = std::env::var("VULKAN_SDK") {
        for sub in ["Bin/glslc.exe", "bin/glslc", "Bin/glslc"] {
            let p = PathBuf::from(&sdk).join(sub);
            if p.exists() {
                return p;
            }
        }
    }
    PathBuf::from("glslc")
}

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let dir = PathBuf::from("shaders");
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");
    println!("cargo:rerun-if-changed=shaders");
    // (source, output name, defines)
    let jobs: &[(&str, &str, &[&str])] = &[
        ("lat_global.comp", "lat_global", &[]),
        ("lat_global.comp", "lat_global_rw", &["-DRW"]),
        ("lat_tex_fetch.comp", "lat_tex_fetch", &[]),
        ("lat_tex_sample.comp", "lat_tex_sample", &[]),
        ("lat_shared.comp", "lat_shared", &[]),
        ("lat_const.comp", "lat_const", &[]),
        ("spin.comp", "spin", &[]),
        ("scatter_global.comp", "scatter_global", &[]),
        ("scatter_tex.comp", "scatter_tex", &[]),
        ("fill.comp", "fill", &[]),
        ("bw_global.comp", "bw_global", &[]),
        ("bw_shared.comp", "bw_shared_v4", &[]),
        ("bw_shared.comp", "bw_shared_u32", &["-DU32"]),
        ("bw_tex.comp", "bw_tex", &[]),
    ];
    // Global-load bandwidth variants (shaders/bw_ld.comp): width x unroll x qualifiers.
    let mut ld: Vec<(String, Vec<String>, bool)> = Vec::new();
    for w in [1, 2, 4] {
        for u in [4, 8, 16] {
            ld.push((format!("bw_ld_w{w}_u{u}_ro"), vec![format!("-DW={w}"), format!("-DU={u}")], false));
        }
    }
    for (w, u) in [(4, 8), (4, 4), (2, 8)] {
        for (q, qual) in [("rr", "readonly restrict"), ("rw", ""), ("co", "coherent readonly")] {
            ld.push((format!("bw_ld_w{w}_u{u}_{q}"), vec![format!("-DW={w}"), format!("-DU={u}"), format!("-DQUAL={qual}")], false));
        }
        ld.push((format!("bw_ld_w{w}_u{u}_nt"), vec![format!("-DW={w}"), format!("-DU={u}")], true));
    }
    let exe = glslc();
    for (src, name, defs) in jobs {
        let dst = out.join(format!("{name}.spv"));
        let status = Command::new(&exe)
            .args(["--target-env=vulkan1.3", "-O"])
            .args(*defs)
            .arg("-I")
            .arg(&dir)
            .arg(dir.join(src))
            .arg("-o")
            .arg(&dst)
            .status()
            .unwrap_or_else(|e| panic!("cannot run glslc ({}): {e}; install the Vulkan SDK or set VULKAN_SDK", exe.display()));
        assert!(status.success(), "glslc failed on {src}");
    }
    for (name, defs, nontemporal) in &ld {
        let dst = out.join(format!("{name}.spv"));
        let status = Command::new(&exe)
            .args(["--target-env=vulkan1.3", "-O"])
            .args(defs)
            .arg("-I")
            .arg(&dir)
            .arg(dir.join("bw_ld.comp"))
            .arg("-o")
            .arg(&dst)
            .status()
            .unwrap_or_else(|e| panic!("cannot run glslc ({}): {e}", exe.display()));
        assert!(status.success(), "glslc failed on bw_ld.comp {defs:?}");
        if *nontemporal {
            add_nontemporal(&dst, &out.join(format!("{name}.spvasm")));
        }
    }
    let mut code = String::from("/// (variant name, SPIR-V) of every shaders/bw_ld.comp variant.\npub const BW_LD: &[(&str, &[u8])] = &[\n");
    for (name, _, _) in &ld {
        code.push_str(&format!("    ({name:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{name}.spv\")).as_slice()),\n"));
    }
    code.push_str("];\n");
    // Math-pipe throughput variants (shaders/pipe.comp): one operation each.
    let ops = ["ffma", "imad", "iadd3", "lop3", "fmnmx", "rsq", "ex2", "uniform", "i64", "f64mnmx", "mix"];
    let pipe_variants: Vec<(String, &str, u32)> = ops.iter().flat_map(|op| [16u32, 32].map(|u| (format!("{op}_u{u}"), *op, u))).collect();
    for (name, op, u) in &pipe_variants {
        let dst = out.join(format!("pipe_{name}.spv"));
        let status = Command::new(&exe)
            .args(["--target-env=vulkan1.3", "-O"])
            .arg(format!("-DOP_{}", op.to_uppercase()))
            .arg(format!("-DUNROLL={u}"))
            .arg("-I")
            .arg(&dir)
            .arg(dir.join("pipe.comp"))
            .arg("-o")
            .arg(&dst)
            .status()
            .unwrap_or_else(|e| panic!("cannot run glslc ({}): {e}", exe.display()));
        assert!(status.success(), "glslc failed on pipe.comp OP_{op} UNROLL {u}");
    }
    code.push_str("/// (operation_u<unroll>, SPIR-V) of every shaders/pipe.comp variant.\npub const PIPE_OPS: &[(&str, &[u8])] = &[\n");
    for (name, _, _) in &pipe_variants {
        code.push_str(&format!("    ({name:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/pipe_{name}.spv\")).as_slice()),\n"));
    }
    code.push_str("];\n");
    std::fs::write(out.join("bw_ld_variants.rs"), code).expect("write bw_ld_variants.rs");
}

fn sdk_tool(name: &str) -> PathBuf {
    let g = glslc();
    match g.parent() {
        Some(p) if p.as_os_str().len() > 0 => p.join(format!("{name}{}", if cfg!(windows) { ".exe" } else { "" })),
        _ => PathBuf::from(name),
    }
}

/// Adds the SPIR-V `Nontemporal` memory operand to every load of the bandwidth data (vector loads:
/// the only vector-typed OpLoads in bw_ld.comp). glslang drops GLSL `nontemporal` without the Vulkan
/// memory model, hence the patch.
fn add_nontemporal(spv: &PathBuf, asm: &PathBuf) {
    let dis = Command::new(sdk_tool("spirv-dis")).arg(spv).arg("-o").arg(asm).status().expect("spirv-dis");
    assert!(dis.success(), "spirv-dis failed");
    let text = std::fs::read_to_string(asm).expect("read spvasm");
    let mut n = 0;
    let patched: String = text
        .lines()
        .map(|l| {
            let t = l.trim_start();
            let is_vec_load = l.contains("= OpLoad %v") && t.split_whitespace().count() == 5;
            if is_vec_load {
                n += 1;
                format!("{l} Nontemporal\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    assert!(n > 0, "no vector loads to mark Nontemporal in {}", spv.display());
    std::fs::write(asm, patched).expect("write spvasm");
    let st = Command::new(sdk_tool("spirv-as")).args(["--target-env", "vulkan1.3"]).arg(asm).arg("-o").arg(spv).status().expect("spirv-as");
    assert!(st.success(), "spirv-as failed");
}
