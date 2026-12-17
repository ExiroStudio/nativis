use anyhow::{bail, Result};

#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
use tracing::{info, warn};

/// Compute UV scale & offset `[scale_x, scale_y, offset_x, offset_y]` for `Fill` (aspect-preserving
/// center crop) when drawing a source frame `(src_w, src_h)` into a monitor viewport `(dst_w, dst_h)`.
pub fn compute_fill_uv_transform(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> [f32; 4] {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return [1.0, 1.0, 0.0, 0.0];
    }
    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;
    if (src_aspect - dst_aspect).abs() < 1e-4 {
        return [1.0, 1.0, 0.0, 0.0];
    }
    if src_aspect > dst_aspect {
        let scale_x = dst_aspect / src_aspect;
        let offset_x = (1.0 - scale_x) * 0.5;
        [scale_x, 1.0, offset_x, 0.0]
    } else {
        let scale_y = src_aspect / dst_aspect;
        let offset_y = (1.0 - scale_y) * 0.5;
        [1.0, scale_y, 0.0, offset_y]
    }
}

#[cfg(windows)]
use windows::{
    core::{Interface, PCSTR},
    Win32::{
        Foundation::{HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::{
                Fxc::{D3DCompile, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3},
                ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE_HARDWARE,
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            },
            Direct3D11::{
                D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
                ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
                D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_WRITE_DISCARD, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
                D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
                D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
                D3D11_VIEWPORT,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
                    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
                    DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIAdapter3, IDXGIDevice,
                IDXGIFactory2, IDXGIFactory6, IDXGISwapChain1,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, DXGI_GPU_PREFERENCE_MINIMUM_POWER,
                DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
                DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_QUERY_VIDEO_MEMORY_INFO,
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
                DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
            },
        },
        UI::WindowsAndMessaging::GetClientRect,
    },
};

#[cfg(windows)]
const VS_SOURCE: &[u8] = b"
cbuffer UvTransform : register(b0) {
    float2 uv_scale;
    float2 uv_offset;
};

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VSOutput main(uint vertex_id : SV_VertexID) {
    VSOutput output;
    float2 raw_uv = float2((vertex_id << 1) & 2, vertex_id & 2);
    output.uv = raw_uv * uv_scale + uv_offset;
    output.pos = float4(raw_uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return output;
}
\0";

#[cfg(windows)]
const PS_NV12_SOURCE: &[u8] = b"
Texture2D y_tex : register(t0);
Texture2D uv_tex : register(t1);
SamplerState sam : register(s0);

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

float4 main(VSOutput input) : SV_Target {
    float y = y_tex.Sample(sam, input.uv).r;
    float2 uv = uv_tex.Sample(sam, input.uv).rg - float2(0.5, 0.5);

    // BT.709 color conversion matrix
    float r = y + 1.5748 * uv.y;
    float g = y - 0.1873 * uv.x - 0.4681 * uv.y;
    float b = y + 1.8556 * uv.x;

    return float4(saturate(float3(r, g, b)), 1.0);
}
\0";

#[cfg(windows)]
const PS_RGBA_SOURCE: &[u8] = b"
Texture2D tex : register(t0);
SamplerState sam : register(s0);

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

float4 main(VSOutput input) : SV_Target {
    return tex.Sample(sam, input.uv);
}
\0";

#[cfg(windows)]
unsafe fn compile_shader(source: &[u8], entry_point: &str, target: &str) -> Result<ID3DBlob> {
    let mut code_blob: Option<ID3DBlob> = None;
    let mut error_blob: Option<ID3DBlob> = None;

    let entry_cstr = std::ffi::CString::new(entry_point)?;
    let target_cstr = std::ffi::CString::new(target)?;

    let hr = D3DCompile(
        source.as_ptr() as _,
        source.len().saturating_sub(1),
        PCSTR::null(),
        None,
        None,
        PCSTR::from_raw(entry_cstr.as_ptr() as _),
        PCSTR::from_raw(target_cstr.as_ptr() as _),
        D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
        0,
        &mut code_blob,
        Some(&mut error_blob),
    );

    if let Err(e) = hr {
        if let Some(err) = error_blob {
            let msg = std::slice::from_raw_parts(
                err.GetBufferPointer() as *const u8,
                err.GetBufferSize(),
            );
            let err_str = String::from_utf8_lossy(msg);
            bail!("Shader compilation failed ({}): {}", target, err_str);
        }
        return Err(e.into());
    }

    code_blob.context("No shader bytecode produced")
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub struct MonitorWindowTarget {
    pub hwnd: HWND,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
struct SwapChainOutput {
    hwnd: isize,
    swap_chain: IDXGISwapChain1,
    render_target_view: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
}

#[cfg(windows)]
#[derive(Default)]
struct PresentMonitorAccum {
    calls: u64,
    new_frames: u64,
    repeats: u64,
    sync_interval: u32,
    block_us: Vec<u64>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastDrawKind {
    None,
    Rgba,
    Nv12,
    ZeroCopy,
}

#[cfg(windows)]
unsafe fn create_preferred_d3d11_device() -> Result<(
    ID3D11Device,
    ID3D11DeviceContext,
    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL,
)> {
    let pref_env = std::env::var("NATIVIS_D3D11_GPU_PREFERENCE")
        .unwrap_or_else(|_| "minimum_power".to_owned())
        .to_ascii_lowercase();

    let preferred_adapter: Option<IDXGIAdapter> = if pref_env == "auto" {
        info!("D3D11 GPU preference set to 'auto' (using DXGI default adapter)");
        None
    } else {
        let gpu_pref = if pref_env == "high_performance" {
            DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE
        } else {
            DXGI_GPU_PREFERENCE_MINIMUM_POWER
        };

        match CreateDXGIFactory1::<IDXGIFactory6>() {
            Ok(factory6) => match factory6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(0, gpu_pref)
            {
                Ok(adapter1) => {
                    if let Ok(desc) = adapter1.GetDesc1() {
                        let name = String::from_utf16_lossy(&desc.Description)
                            .trim_matches('\0')
                            .to_string();
                        info!(
                            "Selected D3D11 adapter via {:?}: '{}' (Vendor=0x{:04X}, Device=0x{:04X}, DedicatedVRAM={} MB)",
                            pref_env,
                            name,
                            desc.VendorId,
                            desc.DeviceId,
                            desc.DedicatedVideoMemory / (1024 * 1024)
                        );
                    }
                    match adapter1.cast::<IDXGIAdapter>() {
                        Ok(a) => Some(a),
                        Err(e) => {
                            warn!("Failed to cast IDXGIAdapter1 to IDXGIAdapter: {:?}; using default adapter", e);
                            None
                        }
                    }
                }
                Err(e) => {
                    warn!("EnumAdapterByGpuPreference({:?}) failed: {:?}; falling back to DXGI default adapter", pref_env, e);
                    None
                }
            },
            Err(e) => {
                warn!("CreateDXGIFactory1<IDXGIFactory6> failed: {:?}; falling back to DXGI default adapter", e);
                None
            }
        }
    };

    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let try_create = |flags: D3D11_CREATE_DEVICE_FLAG| -> Result<(
        ID3D11Device,
        ID3D11DeviceContext,
        windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL,
    )> {
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL_11_0;

        let res = match preferred_adapter.as_ref() {
            Some(adapter) => D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut feature_level),
                Some(&mut context_opt),
            ),
            None => D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut feature_level),
                Some(&mut context_opt),
            ),
        };
        res.context("D3D11CreateDevice failed")?;
        let device = device_opt.context("D3D11Device was null")?;
        let context = context_opt.context("D3D11DeviceContext was null")?;
        Ok((device, context, feature_level))
    };

    match try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT) {
        Ok(res) => Ok(res),
        Err(e) => {
            warn!(
                "D3D11CreateDevice with VIDEO_SUPPORT failed ({:?}); retrying with BGRA_SUPPORT only",
                e
            );
            try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)
        }
    }
}

#[cfg(windows)]
pub struct D3D11Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    outputs: Vec<SwapChainOutput>,
    sampler: ID3D11SamplerState,
    uv_cb: ID3D11Buffer,

    vertex_shader: ID3D11VertexShader,
    pixel_shader_nv12: ID3D11PixelShader,
    pixel_shader_rgba: ID3D11PixelShader,

    // NV12 dynamic textures
    y_texture: Option<ID3D11Texture2D>,
    y_srv: Option<ID3D11ShaderResourceView>,
    uv_texture: Option<ID3D11Texture2D>,
    uv_srv: Option<ID3D11ShaderResourceView>,
    last_video_w: u32,
    last_video_h: u32,

    // RGBA dynamic texture
    rgba_texture: Option<ID3D11Texture2D>,
    rgba_srv: Option<ID3D11ShaderResourceView>,
    last_rgba_w: u32,
    last_rgba_h: u32,

    // Zero-Copy NV12 GPU texture & SRVs
    nv12_gpu_texture: Option<ID3D11Texture2D>,
    nv12_gpu_y_srv: Option<ID3D11ShaderResourceView>,
    nv12_gpu_uv_srv: Option<ID3D11ShaderResourceView>,
    last_zero_copy_w: u32,
    last_zero_copy_h: u32,

    last_draw_kind: LastDrawKind,
    generation: u64,
    present_stats: Vec<PresentMonitorAccum>,
    present_window_start: std::time::Instant,
}

#[cfg(windows)]
impl D3D11Renderer {
    pub fn new(hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        Self::new_for_outputs(
            &[MonitorWindowTarget {
                hwnd,
                width,
                height,
            }],
            1,
        )
    }

    pub fn new_for_outputs(targets: &[MonitorWindowTarget], generation: u64) -> Result<Self> {
        if targets.is_empty() {
            bail!("D3D11Renderer::new_for_outputs requires at least one monitor target");
        }

        info!(
            "Initializing Direct3D 11 renderer for {} monitor output(s) (generation={})...",
            targets.len(),
            generation
        );

        unsafe {
            // 1. Create D3D11 Device & Immediate Context (preferring integrated GPU by default)
            let (device, context, feature_level) = create_preferred_d3d11_device()?;

            // Enable multithread protection for concurrent decode and render threads
            if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
                let _ = multithread.SetMultithreadProtected(true);
                info!("Direct3D 11 Multithread protection enabled on device context");
            }

            info!(
                "Direct3D 11 device created successfully (Feature Level: {:?})",
                feature_level
            );

            // 2. Query DXGI Factory and create per-monitor Flip Discard SwapChains
            let dxgi_device: IDXGIDevice = device.cast()?;
            let dxgi_adapter = dxgi_device.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = dxgi_adapter.GetParent()?;

            let mut outputs = Vec::with_capacity(targets.len());
            for (idx, target) in targets.iter().enumerate() {
                let w = if target.width == 0 {
                    1920
                } else {
                    target.width
                };
                let h = if target.height == 0 {
                    1080
                } else {
                    target.height
                };

                let swap_chain_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2, // Modern 2-buffer Flip Discard Ring
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                    Flags: 0,
                };

                let swap_chain = dxgi_factory
                    .CreateSwapChainForHwnd(&device, target.hwnd, &swap_chain_desc, None, None)
                    .with_context(|| {
                        format!(
                            "CreateSwapChainForHwnd failed for output {} (HWND 0x{:X}, {}x{})",
                            idx, target.hwnd.0 as usize, w, h
                        )
                    })?;

                let _ = dxgi_factory.MakeWindowAssociation(target.hwnd, DXGI_MWA_NO_ALT_ENTER);

                let back_buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
                let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
                device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv_opt))?;
                let rtv = rtv_opt.context("CreateRenderTargetView failed")?;

                info!(
                    "Initialized SwapChain output {}: HWND=0x{:X} ({}x{})",
                    idx, target.hwnd.0 as usize, w, h
                );

                outputs.push(SwapChainOutput {
                    hwnd: target.hwnd.0 as isize,
                    swap_chain,
                    render_target_view: Some(rtv),
                    width: w,
                    height: h,
                });
            }

            // 3. Create UV transform constant buffer (16 bytes)
            let initial_uv: [f32; 4] = [1.0, 1.0, 0.0, 0.0];
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let cb_init = D3D11_SUBRESOURCE_DATA {
                pSysMem: initial_uv.as_ptr() as *const _,
                SysMemPitch: 0,
                SysMemSlicePitch: 0,
            };
            let mut cb_opt: Option<ID3D11Buffer> = None;
            device.CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb_opt))?;
            let uv_cb = cb_opt.context("CreateBuffer (UV constant buffer) failed")?;

            // 4. Create Linear Clamp Sampler
            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut sampler_opt: Option<ID3D11SamplerState> = None;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler_opt))?;
            let sampler = sampler_opt.context("CreateSamplerState failed")?;

            // 5. Compile Shaders
            let vs_blob = compile_shader(VS_SOURCE, "main", "vs_5_0")?;
            let mut vs_opt: Option<ID3D11VertexShader> = None;
            device.CreateVertexShader(
                std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer() as _,
                    vs_blob.GetBufferSize(),
                ),
                None,
                Some(&mut vs_opt),
            )?;
            let vertex_shader = vs_opt.context("CreateVertexShader failed")?;

            let ps_nv12_blob = compile_shader(PS_NV12_SOURCE, "main", "ps_5_0")?;
            let mut ps_nv12_opt: Option<ID3D11PixelShader> = None;
            device.CreatePixelShader(
                std::slice::from_raw_parts(
                    ps_nv12_blob.GetBufferPointer() as _,
                    ps_nv12_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps_nv12_opt),
            )?;
            let pixel_shader_nv12 = ps_nv12_opt.context("CreatePixelShader (NV12) failed")?;

            let ps_rgba_blob = compile_shader(PS_RGBA_SOURCE, "main", "ps_5_0")?;
            let mut ps_rgba_opt: Option<ID3D11PixelShader> = None;
            device.CreatePixelShader(
                std::slice::from_raw_parts(
                    ps_rgba_blob.GetBufferPointer() as _,
                    ps_rgba_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps_rgba_opt),
            )?;
            let pixel_shader_rgba = ps_rgba_opt.context("CreatePixelShader (RGBA) failed")?;

            info!(
                "Direct3D 11 SwapChain(s) (Flip Discard) & Shaders initialized successfully across {} output(s).",
                outputs.len()
            );

            let out_len = outputs.len();
            Ok(Self {
                device,
                context,
                outputs,
                sampler,
                uv_cb,
                vertex_shader,
                pixel_shader_nv12,
                pixel_shader_rgba,
                y_texture: None,
                y_srv: None,
                uv_texture: None,
                uv_srv: None,
                last_video_w: 0,
                last_video_h: 0,
                rgba_texture: None,
                rgba_srv: None,
                last_rgba_w: 0,
                last_rgba_h: 0,
                nv12_gpu_texture: None,
                nv12_gpu_y_srv: None,
                nv12_gpu_uv_srv: None,
                last_zero_copy_w: 0,
                last_zero_copy_h: 0,
                last_draw_kind: LastDrawKind::None,
                generation,
                present_stats: (0..out_len)
                    .map(|_| PresentMonitorAccum::default())
                    .collect(),
                present_window_start: std::time::Instant::now(),
            })
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn upload_bytes(&self) -> u64 {
        let mut total = 0u64;
        if self.y_texture.is_some() {
            total += u64::from(self.last_video_w) * u64::from(self.last_video_h);
        }
        if self.uv_texture.is_some() {
            total += u64::from(self.last_video_w.div_ceil(2))
                * u64::from(self.last_video_h.div_ceil(2))
                * 2;
        }
        if self.rgba_texture.is_some() {
            total += u64::from(self.last_rgba_w) * u64::from(self.last_rgba_h) * 4;
        }
        total
    }

    pub fn renderer_live_bytes(&self) -> u64 {
        let mut total = 0u64;
        if self.nv12_gpu_texture.is_some() {
            total += (u64::from(self.last_zero_copy_w) * u64::from(self.last_zero_copy_h) * 3) / 2;
        }
        // Swapchains use BufferCount = 2, DXGI_FORMAT_B8G8R8A8_UNORM (4 Bpp).
        for out in &self.outputs {
            total += u64::from(out.width) * u64::from(out.height) * 4 * 2;
        }
        total
    }

    pub fn emit_trace_adapter_info(&self) {
        if !nativis_core::frame_trace::is_enabled() {
            return;
        }
        unsafe {
            if let Ok(dxgi_dev) = self.device.cast::<IDXGIDevice>() {
                if let Ok(adapter) = dxgi_dev.GetAdapter() {
                    if let Ok(adapter1) = adapter.cast::<IDXGIAdapter1>() {
                        if let Ok(desc) = adapter1.GetDesc1() {
                            let name = String::from_utf16_lossy(&desc.Description)
                                .trim_matches('\0')
                                .replace(' ', "_");
                            let luid_hi = desc.AdapterLuid.HighPart as u32;
                            let luid_lo = desc.AdapterLuid.LowPart;
                            let luid = (u64::from(luid_hi) << 32) | u64::from(luid_lo);
                            nativis_core::frame_trace::record_comment(format!(
                                "dxgi_adapter name={} vendor_id=0x{:04X} device_id=0x{:04X} luid=0x{:016X} luid_hi=0x{:08X} luid_lo=0x{:08X} dedicated_vram_bytes={} shared_sys_bytes={}",
                                name,
                                desc.VendorId,
                                desc.DeviceId,
                                luid,
                                luid_hi,
                                luid_lo,
                                desc.DedicatedVideoMemory,
                                desc.SharedSystemMemory
                            ));
                        }
                    }
                }
            }
        }
    }

    pub fn query_dxgi_memory_usage(&self) -> (Option<u64>, Option<u64>) {
        unsafe {
            let Ok(dxgi_dev) = self.device.cast::<IDXGIDevice>() else {
                return (None, None);
            };
            let Ok(adapter) = dxgi_dev.GetAdapter() else {
                return (None, None);
            };
            let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() else {
                return (None, None);
            };
            let mut local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let local_ok = adapter3
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local)
                .is_ok();
            let mut nonlocal = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let nonlocal_ok = adapter3
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nonlocal)
                .is_ok();
            (
                local_ok.then_some(local.CurrentUsage),
                nonlocal_ok.then_some(nonlocal.CurrentUsage),
            )
        }
    }

    /// Check client rects of every monitor HWND and resize swapchains whose bounds changed.
    pub fn sync_output_sizes(&mut self) -> Result<()> {
        unsafe {
            for out in &mut self.outputs {
                let mut rc = RECT::default();
                if GetClientRect(HWND(out.hwnd as *mut _), &mut rc).is_ok() {
                    let win_w = (rc.right - rc.left) as u32;
                    let win_h = (rc.bottom - rc.top) as u32;
                    if win_w > 0 && win_h > 0 && (win_w != out.width || win_h != out.height) {
                        self.context.OMSetRenderTargets(None, None);
                        out.render_target_view = None;

                        out.swap_chain.ResizeBuffers(
                            2,
                            win_w,
                            win_h,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            DXGI_SWAP_CHAIN_FLAG(0),
                        )?;

                        let back_buffer: ID3D11Texture2D = out.swap_chain.GetBuffer(0)?;
                        let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
                        self.device.CreateRenderTargetView(
                            &back_buffer,
                            None,
                            Some(&mut rtv_opt),
                        )?;
                        out.render_target_view =
                            Some(rtv_opt.context("Re-creating RenderTargetView failed")?);
                        out.width = win_w;
                        out.height = win_h;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let Some(out) = self.outputs.first_mut() else {
            return Ok(());
        };
        if width == 0 || height == 0 || (out.width == width && out.height == height) {
            return Ok(());
        }

        unsafe {
            self.context.OMSetRenderTargets(None, None);
            out.render_target_view = None;

            out.swap_chain.ResizeBuffers(
                2,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;

            let back_buffer: ID3D11Texture2D = out.swap_chain.GetBuffer(0)?;
            let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
            self.device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv_opt))?;
            out.render_target_view = Some(rtv_opt.context("Re-creating RenderTargetView failed")?);
            out.width = width;
            out.height = height;
        }

        Ok(())
    }

    pub fn width(&self) -> u32 {
        self.outputs.first().map_or(1920, |o| o.width)
    }

    pub fn height(&self) -> u32 {
        self.outputs.first().map_or(1080, |o| o.height)
    }

    /// Sets the pipeline state for `kind` and draws the full-screen triangle into each
    /// monitor's swapchain back buffer with aspect-preserving `Fill` UV coordinates.
    unsafe fn draw_pipeline(&mut self, kind: LastDrawKind) -> Result<()> {
        let (ps, srvs, src_w, src_h): (
            &ID3D11PixelShader,
            [Option<ID3D11ShaderResourceView>; 2],
            u32,
            u32,
        ) = match kind {
            LastDrawKind::None => bail!("No previous frame has been drawn yet"),
            LastDrawKind::Rgba => {
                if self.rgba_srv.is_none() {
                    bail!("RGBA texture not initialized");
                }
                (
                    &self.pixel_shader_rgba,
                    [self.rgba_srv.clone(), None],
                    self.last_rgba_w,
                    self.last_rgba_h,
                )
            }
            LastDrawKind::Nv12 => {
                if self.y_srv.is_none() || self.uv_srv.is_none() {
                    bail!("NV12 textures not initialized");
                }
                (
                    &self.pixel_shader_nv12,
                    [self.y_srv.clone(), self.uv_srv.clone()],
                    self.last_video_w,
                    self.last_video_h,
                )
            }
            LastDrawKind::ZeroCopy => {
                if self.nv12_gpu_y_srv.is_none() || self.nv12_gpu_uv_srv.is_none() {
                    bail!("Zero-copy NV12 textures not initialized");
                }
                (
                    &self.pixel_shader_nv12,
                    [self.nv12_gpu_y_srv.clone(), self.nv12_gpu_uv_srv.clone()],
                    self.last_zero_copy_w,
                    self.last_zero_copy_h,
                )
            }
        };

        let n = if kind == LastDrawKind::Rgba { 1 } else { 2 };
        self.context
            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.context.VSSetShader(&self.vertex_shader, None);
        self.context
            .VSSetConstantBuffers(0, Some(&[Some(self.uv_cb.clone())]));
        self.context.PSSetShader(ps, None);
        self.context
            .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.context.PSSetShaderResources(0, Some(&srvs[..n]));

        for out in &self.outputs {
            if out.render_target_view.is_none() {
                continue;
            }
            let uv_data = compute_fill_uv_transform(src_w, src_h, out.width, out.height);
            self.context.UpdateSubresource(
                &self.uv_cb,
                0,
                None,
                uv_data.as_ptr() as *const _,
                0,
                0,
            );

            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: out.width as f32,
                Height: out.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(std::slice::from_ref(&out.render_target_view)), None);
            self.context.Draw(3, 0);
        }

        self.last_draw_kind = kind;
        Ok(())
    }

    /// Redraws the last frame from the persistent textures (no CPU data needed) and presents.
    /// Required because the swapchain is FLIP_DISCARD: the back buffer is undefined after Present.
    pub fn re_present_last_frame(&mut self) -> Result<()> {
        unsafe {
            self.draw_pipeline(self.last_draw_kind)?;
        }
        self.present_frame(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_nv12(
        &mut self,
        y_data: &[u8],
        y_stride: u32,
        y_w: u32,
        y_h: u32,
        uv_data: &[u8],
        uv_stride: u32,
        uv_w: u32,
        uv_h: u32,
    ) -> Result<()> {
        unsafe {
            // 1. Recreate Y & UV dynamic textures if dimensions changed
            if self.last_video_w != y_w || self.last_video_h != y_h || self.y_texture.is_none() {
                let y_desc = D3D11_TEXTURE2D_DESC {
                    Width: y_w,
                    Height: y_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut y_tex: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&y_desc, None, Some(&mut y_tex))?;
                let y_texture = y_tex.unwrap();

                let mut y_srv: Option<ID3D11ShaderResourceView> = None;
                self.device
                    .CreateShaderResourceView(&y_texture, None, Some(&mut y_srv))?;

                let uv_desc = D3D11_TEXTURE2D_DESC {
                    Width: uv_w,
                    Height: uv_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut uv_tex: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&uv_desc, None, Some(&mut uv_tex))?;
                let uv_texture = uv_tex.unwrap();

                let mut uv_srv: Option<ID3D11ShaderResourceView> = None;
                self.device
                    .CreateShaderResourceView(&uv_texture, None, Some(&mut uv_srv))?;

                self.y_texture = Some(y_texture);
                self.y_srv = y_srv;
                self.uv_texture = Some(uv_texture);
                self.uv_srv = uv_srv;
                self.last_video_w = y_w;
                self.last_video_h = y_h;
            }

            // 2. Upload Y plane data via Map/Unmap
            let y_tex = self.y_texture.as_ref().unwrap();
            let mut mapped_y = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(y_tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_y))?;
            let dst_y = mapped_y.pData as *mut u8;
            for row in 0..y_h {
                let src_offset = (row * y_stride) as usize;
                let dst_offset = (row * mapped_y.RowPitch) as usize;
                if src_offset + (y_w as usize) <= y_data.len() {
                    std::ptr::copy_nonoverlapping(
                        y_data.as_ptr().add(src_offset),
                        dst_y.add(dst_offset),
                        y_w as usize,
                    );
                }
            }
            self.context.Unmap(y_tex, 0);

            // 3. Upload UV plane data via Map/Unmap
            let uv_tex = self.uv_texture.as_ref().unwrap();
            let mut mapped_uv = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(uv_tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_uv))?;
            let dst_uv = mapped_uv.pData as *mut u8;
            let uv_row_bytes = (uv_w * 2) as usize;
            for row in 0..uv_h {
                let src_offset = (row * uv_stride) as usize;
                let dst_offset = (row * mapped_uv.RowPitch) as usize;
                if src_offset + uv_row_bytes <= uv_data.len() {
                    std::ptr::copy_nonoverlapping(
                        uv_data.as_ptr().add(src_offset),
                        dst_uv.add(dst_offset),
                        uv_row_bytes,
                    );
                }
            }
            self.context.Unmap(uv_tex, 0);

            self.draw_pipeline(LastDrawKind::Nv12)?;
        }

        Ok(())
    }

    pub fn draw_rgba(&mut self, data: &[u8], width: u32, height: u32) -> Result<()> {
        unsafe {
            if self.last_rgba_w != width
                || self.last_rgba_h != height
                || self.rgba_texture.is_none()
            {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let texture = tex.unwrap();

                let mut srv: Option<ID3D11ShaderResourceView> = None;
                self.device
                    .CreateShaderResourceView(&texture, None, Some(&mut srv))?;

                self.rgba_texture = Some(texture);
                self.rgba_srv = srv;
                self.last_rgba_w = width;
                self.last_rgba_h = height;
            }

            let tex = self.rgba_texture.as_ref().unwrap();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            let dst = mapped.pData as *mut u8;
            let row_bytes = (width * 4) as usize;
            for row in 0..height {
                let src_offset = (row as usize) * row_bytes;
                let dst_offset = (row as usize) * (mapped.RowPitch as usize);
                if src_offset + row_bytes <= data.len() {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr().add(src_offset),
                        dst.add(dst_offset),
                        row_bytes,
                    );
                }
            }
            self.context.Unmap(tex, 0);

            self.draw_pipeline(LastDrawKind::Rgba)?;
        }

        Ok(())
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn draw_d3d11_texture(
        &mut self,
        src_texture: &ID3D11Texture2D,
        subresource_index: u32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        unsafe {
            // 1. Recreate NV12 staging texture and SRVs if video size changed
            if self.last_zero_copy_w != width
                || self.last_zero_copy_h != height
                || self.nv12_gpu_texture.is_none()
            {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let texture = tex.unwrap();

                let mut y_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                y_srv_desc.Anonymous.Texture2D.MostDetailedMip = 0;
                y_srv_desc.Anonymous.Texture2D.MipLevels = 1;
                let mut y_srv: Option<ID3D11ShaderResourceView> = None;
                self.device.CreateShaderResourceView(
                    &texture,
                    Some(&y_srv_desc),
                    Some(&mut y_srv),
                )?;

                let mut uv_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R8G8_UNORM,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                uv_srv_desc.Anonymous.Texture2D.MostDetailedMip = 0;
                uv_srv_desc.Anonymous.Texture2D.MipLevels = 1;
                let mut uv_srv: Option<ID3D11ShaderResourceView> = None;
                self.device.CreateShaderResourceView(
                    &texture,
                    Some(&uv_srv_desc),
                    Some(&mut uv_srv),
                )?;

                self.nv12_gpu_texture = Some(texture);
                self.nv12_gpu_y_srv = y_srv;
                self.nv12_gpu_uv_srv = uv_srv;
                self.last_zero_copy_w = width;
                self.last_zero_copy_h = height;
            }

            // 2. Hardware GPU DMA copy (VRAM to VRAM) from decoder slice to our texture
            let dst_tex = self.nv12_gpu_texture.as_ref().unwrap();
            self.context.CopySubresourceRegion(
                dst_tex,
                0,
                0,
                0,
                0,
                src_texture,
                subresource_index,
                None,
            );

            self.draw_pipeline(LastDrawKind::ZeroCopy)?;
        }
        Ok(())
    }

    pub fn present(&mut self) -> Result<()> {
        self.present_frame(true)
    }

    pub fn present_frame(&mut self, is_new_frame: bool) -> Result<()> {
        let trace_on = nativis_core::frame_trace::is_enabled();
        if self.present_stats.len() != self.outputs.len() {
            self.present_stats
                .resize_with(self.outputs.len(), PresentMonitorAccum::default);
        }
        unsafe {
            // Sync to VSync once on output 0, then flip secondary outputs immediately
            // so multi-monitor systems do not block N * 16.6ms sequentially.
            for (idx, out) in self.outputs.iter().enumerate() {
                let sync_interval = if idx == 0 { 1 } else { 0 };
                let t0 = if trace_on {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                out.swap_chain
                    .Present(sync_interval, DXGI_PRESENT(0))
                    .ok()
                    .with_context(|| format!("SwapChain Present failed on output {}", idx))?;
                if let Some(started) = t0 {
                    let acc = &mut self.present_stats[idx];
                    acc.calls += 1;
                    if is_new_frame {
                        acc.new_frames += 1;
                    } else {
                        acc.repeats += 1;
                    }
                    acc.sync_interval = sync_interval;
                    acc.block_us.push(started.elapsed().as_micros() as u64);
                }
            }
        }
        if trace_on && self.present_window_start.elapsed() >= std::time::Duration::from_secs(1) {
            let t_ticks = nativis_core::frame_trace::now_ticks();
            for (idx, acc) in self.present_stats.iter_mut().enumerate() {
                if acc.calls > 0 {
                    acc.block_us.sort_unstable();
                    let p50 = nativis_core::frame_trace::percentile_u64(&acc.block_us, 0.50);
                    let p99 = nativis_core::frame_trace::percentile_u64(&acc.block_us, 0.99);
                    nativis_core::frame_trace::record_comment(format!(
                        "present_stats t={} monitor={} calls={} new={} repeat={} block_us_p50={} block_us_p99={} sync_interval={}",
                        t_ticks, idx, acc.calls, acc.new_frames, acc.repeats, p50, p99, acc.sync_interval
                    ));
                    acc.calls = 0;
                    acc.new_frames = 0;
                    acc.repeats = 0;
                    acc.block_us.clear();
                }
            }
            self.present_window_start = std::time::Instant::now();
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub struct D3D11Renderer;

#[cfg(not(windows))]
impl D3D11Renderer {
    pub fn new(_hwnd: isize, _width: u32, _height: u32) -> Result<Self> {
        bail!("D3D11Renderer is only supported on Windows targets");
    }

    pub fn re_present_last_frame(&mut self) -> Result<()> {
        bail!("D3D11Renderer is only supported on Windows targets");
    }
}

#[cfg(test)]
mod tests {
    use super::compute_fill_uv_transform;

    #[test]
    fn test_fill_uv_transform_matching_aspect() {
        assert_eq!(
            compute_fill_uv_transform(3840, 2160, 1920, 1080),
            [1.0, 1.0, 0.0, 0.0]
        );
        assert_eq!(
            compute_fill_uv_transform(3840, 2160, 1280, 720),
            [1.0, 1.0, 0.0, 0.0]
        );
    }

    #[test]
    fn test_fill_uv_transform_ultrawide_and_narrow_monitors() {
        // 16:9 source on 4:3 monitor -> crop horizontally
        let [sx, sy, ox, oy] = compute_fill_uv_transform(1920, 1080, 1600, 1200);
        assert!((sx - 0.75).abs() < 1e-4);
        assert_eq!(sy, 1.0);
        assert!((ox - 0.125).abs() < 1e-4);
        assert_eq!(oy, 0.0);

        // 16:9 source on 21:9 ultrawide -> crop vertically
        let [sx2, sy2, ox2, oy2] = compute_fill_uv_transform(1920, 1080, 2560, 1080);
        assert_eq!(sx2, 1.0);
        assert!((sy2 - 0.75).abs() < 1e-4);
        assert_eq!(ox2, 0.0);
        assert!((oy2 - 0.125).abs() < 1e-4);
    }

    #[test]
    fn test_fill_uv_transform_zero_bounds() {
        assert_eq!(
            compute_fill_uv_transform(0, 1080, 1920, 1080),
            [1.0, 1.0, 0.0, 0.0]
        );
        assert_eq!(
            compute_fill_uv_transform(1920, 1080, 0, 0),
            [1.0, 1.0, 0.0, 0.0]
        );
    }
}
