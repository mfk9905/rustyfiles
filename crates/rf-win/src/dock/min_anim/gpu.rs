//! D3D11 + DirectComposition topmost click-through overlay renderer for Genie/Scale flights.
//!
//! Created lazily on the first animation flight and torn down when the feature is turned off,
//! keeping idle CPU and GPU memory usage at zero.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_TOPMOST, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, Interface, PCSTR, w};

use super::math::{GENIE_ROWS, RectI, Vertex};

const SHADER_SRC: &str = include_str!("shader.hlsl");
const MAX_VERTS: usize = (GENIE_ROWS + 1) * 6;
const INSTANT_FLUSH: Duration = Duration::from_micros(500);
const INSTANT_FLUSH_LIMIT: u32 = 3;

pub(crate) fn is_device_lost(e: &windows::core::Error) -> bool {
    e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET
}

/// D3D11 + DirectComposition state owned exclusively by the `rf-min-anim` engine thread.
pub(crate) struct OverlayRenderer {
    hwnd: HWND,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    factory: IDXGIFactory2,
    dcomp: IDCompositionDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
    sc: Option<IDXGISwapChain1>,
    rtv: Option<ID3D11RenderTargetView>,
    mon_rect: RectI,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    vb: ID3D11Buffer,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    srv: Option<ID3D11ShaderResourceView>,
    visible: bool,
    instant_flushes: u32,
}

unsafe fn compile_shader(entry: &str, target: &str) -> Result<Vec<u8>, String> {
    let (mut blob, mut err): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
    let (name, entry_z, target_z) = ("min_anim.hlsl\0", format!("{entry}\0"), format!("{target}\0"));
    let res = unsafe {
        D3DCompile(
            SHADER_SRC.as_ptr() as *const c_void,
            SHADER_SRC.len(),
            PCSTR(name.as_ptr()),
            None,
            None,
            PCSTR(entry_z.as_ptr()),
            PCSTR(target_z.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut err),
        )
    };
    if let Err(e) = res {
        let msg = unsafe {
            err.map(|b| {
                let ptr = b.GetBufferPointer() as *const u8;
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
            })
            .unwrap_or_else(|| e.to_string())
        };
        return Err(format!("shader {entry}/{target}: {msg}"));
    }
    let blob = blob.ok_or_else(|| format!("shader {entry}/{target}: empty blob"))?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec()
    };
    Ok(bytes)
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
}

impl OverlayRenderer {
    pub(crate) fn new() -> Result<Self, String> {
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
            let class = w!("RustyfilesMinAnimOverlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
            let ex = WS_EX_TOPMOST
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_NOREDIRECTIONBITMAP;
            let hwnd = CreateWindowExW(ex, class, w!(""), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst.into()), None)
                .map_err(|e| format!("CreateWindowExW: {e}"))?;

            let create_dev = |kind| {
                let (mut dev, mut ctx) = (None, None);
                D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .map(|()| (dev, ctx))
            };
            let (dev, ctx) = match create_dev(D3D_DRIVER_TYPE_HARDWARE)
                .or_else(|_| create_dev(D3D_DRIVER_TYPE_WARP))
            {
                Ok((Some(d), Some(c))) => (d, c),
                Ok(_) => {
                    let _ = DestroyWindow(hwnd);
                    return Err("D3D11CreateDevice returned null".into());
                }
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    return Err(format!("D3D11CreateDevice: {e}"));
                }
            };

            let dxgi_dev: IDXGIDevice = dev.cast().map_err(|e| format!("cast IDXGIDevice: {e}"))?;
            let factory: IDXGIFactory2 = CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_dev)
                .map_err(|e| format!("DCompositionCreateDevice: {e}"))?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd: {e}"))?;
            let visual = dcomp.CreateVisual().map_err(|e| format!("CreateVisual: {e}"))?;
            target.SetRoot(&visual).map_err(|e| format!("SetRoot: {e}"))?;
            dcomp.Commit().map_err(|e| format!("Commit: {e}"))?;

            let vs_bytes = compile_shader("VSMain", "vs_5_0")?;
            let ps_bytes = compile_shader("PSMain", "ps_5_0")?;
            let mut vs = None;
            dev.CreateVertexShader(&vs_bytes, None, Some(&mut vs)).map_err(|e| format!("CreateVertexShader: {e}"))?;
            let mut ps = None;
            dev.CreatePixelShader(&ps_bytes, None, Some(&mut ps)).map_err(|e| format!("CreatePixelShader: {e}"))?;
            let (Some(vs), Some(ps)) = (vs, ps) else {
                let _ = DestroyWindow(hwnd);
                return Err("shader creation returned null".into());
            };

            let elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: windows::core::s!("POSITION"),
                    SemanticIndex: 0,
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: windows::core::s!("TEXCOORD"),
                    SemanticIndex: 0,
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: windows::core::s!("TEXCOORD"),
                    SemanticIndex: 1,
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut layout = None;
            dev.CreateInputLayout(&elems, &vs_bytes, Some(&mut layout))
                .map_err(|e| format!("CreateInputLayout: {e}"))?;
            let layout = layout.ok_or_else(|| "CreateInputLayout returned null".to_string())?;

            let vb_desc = D3D11_BUFFER_DESC {
                ByteWidth: (MAX_VERTS * size_of::<Vertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut vb = None;
            dev.CreateBuffer(&vb_desc, None, Some(&mut vb)).map_err(|e| format!("CreateBuffer: {e}"))?;
            let vb = vb.ok_or_else(|| "CreateBuffer returned null".to_string())?;

            let blend_desc = D3D11_BLEND_DESC {
                AlphaToCoverageEnable: BOOL(0),
                IndependentBlendEnable: BOOL(0),
                RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: BOOL(1),
                    SrcBlend: D3D11_BLEND_ONE,
                    DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ONE,
                    DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                }; 8],
            };
            let mut blend = None;
            dev.CreateBlendState(&blend_desc, Some(&mut blend)).map_err(|e| format!("CreateBlendState: {e}"))?;
            let blend = blend.ok_or_else(|| "CreateBlendState returned null".to_string())?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            dev.CreateSamplerState(&samp_desc, Some(&mut sampler)).map_err(|e| format!("CreateSamplerState: {e}"))?;
            let sampler = sampler.ok_or_else(|| "CreateSamplerState returned null".to_string())?;

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: BOOL(1),
                ..Default::default()
            };
            let mut raster = None;
            dev.CreateRasterizerState(&rast_desc, Some(&mut raster)).map_err(|e| format!("CreateRasterizerState: {e}"))?;
            let raster = raster.ok_or_else(|| "CreateRasterizerState returned null".to_string())?;

            Ok(Self {
                hwnd,
                dev,
                ctx,
                factory,
                dcomp,
                target,
                visual,
                sc: None,
                rtv: None,
                mon_rect: RectI::default(),
                vs,
                ps,
                layout,
                vb,
                blend,
                sampler,
                raster,
                srv: None,
                visible: false,
                instant_flushes: 0,
            })
        }
    }

    pub(crate) fn overlay_hwnd(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Positions the overlay over `mon_rect` and ensures a matching composition swap chain.
    pub(crate) fn prepare_monitor(&mut self, mon_rect: RectI) -> windows::core::Result<()> {
        let w = mon_rect.width().max(1) as u32;
        let h = mon_rect.height().max(1) as u32;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                mon_rect.left,
                mon_rect.top,
                w as i32,
                h as i32,
                SWP_NOACTIVATE,
            );
            let same_size = self.mon_rect.width() == mon_rect.width() && self.mon_rect.height() == mon_rect.height();
            if self.sc.is_none() || !same_size {
                self.rtv = None;
                self.ctx.ClearState();
                self.ctx.Flush();
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: BOOL(0),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    Flags: 0,
                };
                let sc = self.factory.CreateSwapChainForComposition(&self.dev, &desc, None)?;
                self.visual.SetContent(&sc)?;
                self.dcomp.Commit()?;
                let back: ID3D11Texture2D = sc.GetBuffer(0)?;
                let mut rtv = None;
                self.dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
                if let Some(ref r) = rtv {
                    self.ctx.ClearRenderTargetView(r, &[0.0; 4]);
                    let _ = sc.Present(0, DXGI_PRESENT(0));
                }
                self.rtv = rtv;
                self.sc = Some(sc);
            }
            self.mon_rect = mon_rect;
        }
        Ok(())
    }

    /// Uploads a premultiplied BGRA snapshot and generates its full mip chain on the GPU.
    pub(crate) fn upload_texture(&mut self, width: u32, height: u32, bgra: &[u8]) -> windows::core::Result<()> {
        if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
            return Ok(());
        }
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 0,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            };
            let mut tex = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            self.ctx.UpdateSubresource(&tex, 0, None, bgra.as_ptr() as *const c_void, width * 4, 0);

            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: u32::MAX },
                },
            };
            let mut srv = None;
            self.dev.CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))?;
            if let Some(ref s) = srv {
                self.ctx.GenerateMips(s);
            }
            self.srv = srv;
        }
        Ok(())
    }

    pub(crate) fn release_texture(&mut self) {
        self.srv = None;
    }

    pub(crate) fn draw_frame(&mut self, vertices: &[Vertex]) -> windows::core::Result<()> {
        let (Some(sc), Some(rtv), Some(srv)) = (self.sc.as_ref(), self.rtv.as_ref(), self.srv.as_ref()) else {
            return Ok(());
        };
        let count = vertices.len().min(MAX_VERTS);
        unsafe {
            let clear = [0.0f32, 0.0, 0.0, 0.0];
            self.ctx.ClearRenderTargetView(rtv, &clear);
            if count > 0 {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(&self.vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
                std::ptr::copy_nonoverlapping(
                    vertices.as_ptr(),
                    mapped.pData as *mut Vertex,
                    count,
                );
                self.ctx.Unmap(&self.vb, 0);

                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: self.mon_rect.width().max(1) as f32,
                    Height: self.mon_rect.height().max(1) as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                self.ctx.RSSetViewports(Some(&[vp]));
                self.ctx.RSSetState(&self.raster);
                self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
                self.ctx.OMSetBlendState(&self.blend, None, u32::MAX);
                self.ctx.IASetInputLayout(&self.layout);
                self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                let stride = size_of::<Vertex>() as u32;
                let offset = 0u32;
                let vbs = [Some(self.vb.clone())];
                self.ctx.IASetVertexBuffers(0, 1, Some(vbs.as_ptr()), Some(&stride), Some(&offset));
                self.ctx.VSSetShader(&self.vs, None);
                self.ctx.PSSetShader(&self.ps, None);
                self.ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                self.ctx.Draw(count as u32, 0);
            }
            sc.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    pub(crate) fn show(&mut self) {
        if !self.visible {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    self.mon_rect.left,
                    self.mon_rect.top,
                    self.mon_rect.width().max(1),
                    self.mon_rect.height().max(1),
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }

    pub(crate) fn hide(&mut self) {
        if self.visible {
            if let (Some(sc), Some(rtv)) = (self.sc.as_ref(), self.rtv.as_ref()) {
                unsafe {
                    self.ctx.ClearRenderTargetView(rtv, &[0.0; 4]);
                    let _ = sc.Present(0, DXGI_PRESENT(0));
                }
            }
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        self.release_texture();
    }

    /// Waits for the next display refresh via `DwmFlush`, falling back to a short sleep
    /// if the compositor returns immediately (preventing a busy loop).
    pub(crate) fn pace(&mut self) {
        let start = Instant::now();
        let ok = unsafe { DwmFlush().is_ok() };
        if !ok || start.elapsed() < INSTANT_FLUSH {
            self.instant_flushes = self.instant_flushes.saturating_add(1);
            if self.instant_flushes >= INSTANT_FLUSH_LIMIT {
                std::thread::sleep(Duration::from_millis(8));
            }
        } else {
            self.instant_flushes = 0;
        }
    }
}

impl Drop for OverlayRenderer {
    fn drop(&mut self) {
        self.hide();
        self.srv = None;
        self.rtv = None;
        self.sc = None;
        unsafe {
            let _ = self.visual.SetContent(None::<&windows::core::IUnknown>);
            let _ = self.target.SetRoot(None::<&IDCompositionVisual>);
            let _ = self.dcomp.Commit();
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
