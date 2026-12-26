//! Native Windows build step. The pack is optional at run time. Layout changes
//! produce a different HLSL digest and automatically select normal compilation.
use super::primitive_shader::{DEFAULT_MATERIAL, SpriteViews, primitive_source};
use naga::back::hlsl;
use naga::valid::{Capabilities, ValidationFlags, Validator};
use sha2::{Digest, Sha256};
use std::{env, ffi::CString, fmt::Write, fs, path::PathBuf};
use windows::{Win32::Graphics::Direct3D::Fxc, core::PCSTR};

fn options(hud: bool) -> hlsl::Options {
    // Mirror the camera, sprite, lamp and transport groups in Renderer.
    // CBVs, SRVs and samplers have independent sequential register spaces.
    let mut opts = hlsl::Options {
        fake_missing_bindings: false,
        ..Default::default()
    };
    let groups: &[&[u8]] = &[b"b", b"tstttt", b"tbt", b"tstttt"];
    let (mut cbv, mut srv, mut sampler) = (0, 0, 0);
    for (group, entries) in groups.iter().take(if hud { 2 } else { 4 }).enumerate() {
        for (binding, kind) in entries.iter().enumerate() {
            let next = match kind {
                b'b' => &mut cbv,
                b't' => &mut srv,
                b's' => &mut sampler,
                _ => unreachable!(),
            };
            opts.binding_map.insert(
                naga::ResourceBinding {
                    group: group as u32,
                    binding: binding as u32,
                },
                hlsl::BindTarget {
                    register: *next,
                    ..Default::default()
                },
            );
            *next += 1;
        }
    }
    // wgpu-core always requests FIRST_VERTEX_INSTANCE and NUM_WORK_GROUPS.
    opts.special_constants_binding = Some(hlsl::BindTarget {
        register: cbv,
        ..Default::default()
    });
    opts
}

fn compile(hlsl: &str, entry: &str, profile: &str) -> Vec<u8> {
    let name = CString::new(entry).unwrap();
    let target = CString::new(profile).unwrap();
    let mut result = None;
    // SAFETY: the source slice, NUL-terminated names and output pointer stay
    // live through D3DCompile. There are no includes or user-defined macros.
    unsafe {
        Fxc::D3DCompile(
            hlsl.as_ptr().cast(),
            hlsl.len(),
            PCSTR(c"MIR primitive shader".as_ptr().cast()),
            None,
            None,
            PCSTR(name.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            Fxc::D3DCOMPILE_ENABLE_STRICTNESS,
            0,
            &mut result,
            None,
        )
        .unwrap_or_else(|e| panic!("FXC failed for {entry} ({profile}): {e}"));
        let blob = result.expect("FXC returned no bytecode");
        // Copy the complete initialized range before dropping the owning COM object.
        std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()).to_vec()
    }
}

pub fn run() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let wgsl = primitive_source(DEFAULT_MATERIAL, SpriteViews::SrgbAndLinear);
    let module = naga::front::wgsl::parse_str(&wgsl).expect("primitive WGSL");
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("valid primitive WGSL");
    let mut table = String::from("&[\n");
    let mut seen = std::collections::BTreeSet::new();
    for (index, fs) in module.entry_points.iter().enumerate() {
        if fs.stage != naga::ShaderStage::Fragment {
            continue;
        }
        let opts = options(fs.name == "fs_game_hud");
        let vs = module
            .entry_points
            .iter()
            .position(|ep| ep.name == "vs_main")
            .unwrap();
        let fragment = hlsl::FragmentEntryPoint::new(&module, &fs.name).unwrap();
        for (i, profile, inputs) in [(index, "ps_5_1", None), (vs, "vs_5_1", Some(&fragment))] {
            let mut source = String::new();
            let reflection = hlsl::Writer::new(&mut source, &opts)
                .write(&module, &info, inputs)
                .expect("primitive HLSL");
            let entry = reflection.entry_point_names[i]
                .as_ref()
                .expect("primitive bindings");
            let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
            if !seen.insert((digest, entry.clone(), profile)) {
                continue;
            }
            let bytes = compile(&source, entry, profile);
            assert!(bytes.starts_with(b"DXBC"));
            let file = format!("{}.dxbc", seen.len());
            fs::write(out.join(&file), bytes).unwrap();
            writeln!(
                table,
                r#"({digest:?}, {entry:?}, {profile:?}, include_bytes!("{file}")),"#
            )
            .unwrap();
        }
    }
    assert!(!seen.is_empty());
    table.push_str("]\n");
    fs::write(out.join("fxc.rs"), table).unwrap();
}
