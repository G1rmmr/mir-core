//! Optional, driver-versioned DX12 graphics PSOs for MIR's built-in primitives.
//! A session value is immutable. Store one library per key so concurrent builds
//! cannot overwrite one another and a changed pipeline never needs a rewrite.
use super::fxc_cache::hash;
use std::{
    hash::{Hash, Hasher},
    io::Write,
};
use windows::{
    core::{w, Interface, GUID},
    Win32::Graphics::Direct3D12::*,
};

type Key = [u8; 32];
const HEADER: usize = 32;
const LIMIT: usize = 4 * 1024 * 1024;
type LayoutDesc<'a> = crate::RenderPipelineDescriptor<
    'a,
    super::PipelineLayout,
    super::ShaderModule,
    super::PipelineCache,
>;

pub(super) struct Cache {
    device: ID3D12Device9,
    session: ID3D12ShaderCacheSession,
    trace: bool,
}

impl Cache {
    pub(super) fn open(raw: &ID3D12Device) -> Option<Self> {
        let option = std::env::var_os("MIR_DX12_PSO_CACHE")?;
        let trace = option == "trace";
        if !trace && option != "1" {
            return None;
        }
        let result = Self::create(raw, trace);
        if result.is_none() && trace {
            let _ = writeln!(std::io::stderr(), "MIR PSO unavailable");
        }
        result
    }

    fn create(raw: &ID3D12Device, trace: bool) -> Option<Self> {
        let device = raw.cast::<ID3D12Device9>().ok()?;
        let mut info = D3D12_FEATURE_DATA_SHADER_CACHE::default();
        // SAFETY: type and length match the requested D3D12 feature.
        unsafe {
            raw.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_CACHE,
                (&mut info as *mut D3D12_FEATURE_DATA_SHADER_CACHE).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        }
        .ok()?;
        if !info
            .SupportFlags
            .contains(D3D12_SHADER_CACHE_SUPPORT_LIBRARY)
        {
            return None;
        }
        let desc = D3D12_SHADER_CACHE_SESSION_DESC {
            Identifier: GUID::from_u128(0x77da131f_9853_4a63_bd1e_1f602683522f),
            Mode: D3D12_SHADER_CACHE_MODE_DISK,
            Flags: D3D12_SHADER_CACHE_FLAG_DRIVER_VERSIONED,
            MaximumInMemoryCacheSizeBytes: 8 * 1024 * 1024,
            MaximumInMemoryCacheEntries: 64,
            MaximumValueFileSizeBytes: 64 * 1024 * 1024,
            Version: 1,
        };
        let mut session = None;
        // SAFETY: local descriptor and typed output live through the call.
        unsafe { device.CreateShaderCacheSession(&desc, &mut session) }.ok()?;
        Some(Self {
            device,
            session: session?,
            trace,
        })
    }

    fn report(&self, event: &str) {
        if self.trace {
            let _ = writeln!(std::io::stderr(), "MIR PSO {event}");
        }
    }

    pub(super) fn entry<'a>(
        &'a self,
        desc: &LayoutDesc<'_>,
        native: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    ) -> Option<Entry<'a>> {
        if desc.vertex_stage.module.raw_name.as_ref()?.to_bytes() != b"MIR primitive shader"
            || desc.cache.is_some()
        {
            return None;
        }
        let mut state = std::collections::hash_map::DefaultHasher::new();
        (
            desc.primitive,
            &desc.depth_stencil,
            desc.multisample,
            desc.color_targets,
            desc.multiview,
            desc.vertex_buffers.len(),
        )
            .hash(&mut state);
        for slot in desc.vertex_buffers {
            (slot.array_stride, slot.step_mode, slot.attributes).hash(&mut state);
        }
        // This key only locates a candidate. LoadGraphicsPipeline must also
        // validate the full live descriptor, including all fixed-function state.
        let mut input = Vec::with_capacity(128);
        input.extend_from_slice(b"MIR-DX12-PSO-v1");
        input.extend_from_slice(&desc.layout.root_digest?);
        input.extend_from_slice(&state.finish().to_le_bytes());
        for stage in [&native.VS, &native.PS] {
            if stage.pShaderBytecode.is_null() || stage.BytecodeLength == 0 {
                return None;
            }
            // SAFETY: called synchronously before the owned shader blobs are destroyed.
            let code = unsafe {
                std::slice::from_raw_parts(stage.pShaderBytecode.cast(), stage.BytecodeLength)
            };
            input.extend_from_slice(&hash(code)?);
        }
        Some(Entry {
            cache: self,
            key: hash(&input)?,
        })
    }
}

pub(super) struct Entry<'a> {
    cache: &'a Cache,
    key: Key,
}

impl Entry<'_> {
    pub(super) fn load(
        &self,
        desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    ) -> Option<ID3D12PipelineState> {
        let result = self.read(desc);
        self.cache
            .report(if result.is_some() { "hit" } else { "miss" });
        result
    }

    fn read(&self, desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> Option<ID3D12PipelineState> {
        let key = self.key.as_ptr().cast();
        let len = self.key.len() as u32;
        let mut size = 0;
        let session = &self.cache.session;
        // SAFETY: the first call queries the length. The second call supplies
        // that exact capacity. No truncated or oversized input reaches D3D12.
        unsafe { session.FindValue(key, len, std::ptr::null_mut(), &mut size) }.ok()?;
        if !(HEADER + 1..=LIMIT).contains(&(size as usize)) {
            return None;
        }
        let mut record = vec![0; size as usize];
        unsafe { session.FindValue(key, len, record.as_mut_ptr().cast(), &mut size) }.ok()?;
        if size as usize != record.len() {
            return None;
        }
        let checksum: Key = record[..HEADER].try_into().ok()?;
        record[..HEADER].copy_from_slice(&self.key);
        if hash(&record)? != checksum {
            return None;
        }
        // SAFETY: the driver borrows these bytes. The private library is never
        // cloned or shared and is dropped before record on every return path.
        let library: ID3D12PipelineLibrary =
            unsafe { self.cache.device.CreatePipelineLibrary(&record[HEADER..]) }.ok()?;
        let pipeline = unsafe { library.LoadGraphicsPipeline(w!("mir"), desc) }.ok();
        drop(library);
        pipeline
    }

    pub(super) fn store(&self, pipeline: &ID3D12PipelineState) {
        let ok = self.write(pipeline).is_some();
        self.cache
            .report(if ok { "stored" } else { "store skipped" });
    }

    fn write(&self, pipeline: &ID3D12PipelineState) -> Option<()> {
        // SAFETY: no backing bytes, one writer, and the PSO belongs to this device.
        let library: ID3D12PipelineLibrary =
            unsafe { self.cache.device.CreatePipelineLibrary(&[]) }.ok()?;
        unsafe { library.StorePipeline(w!("mir"), pipeline) }.ok()?;
        let size = unsafe { library.GetSerializedSize() };
        if !(1..=LIMIT - HEADER).contains(&size) {
            return None;
        }
        let mut record = vec![0; HEADER + size];
        record[..HEADER].copy_from_slice(&self.key);
        // SAFETY: size was queried on this unmodified library.
        unsafe { library.Serialize(&mut record[HEADER..]) }.ok()?;
        let checksum = hash(&record)?;
        record[..HEADER].copy_from_slice(&checksum);
        unsafe {
            self.cache.session.StoreValue(
                self.key.as_ptr().cast(),
                self.key.len() as u32,
                record.as_ptr().cast(),
                record.len() as u32,
            )
        }
        .ok()
    }
}
