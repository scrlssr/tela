//! Captura de tela pela GPU (DXGI Desktop Duplication), só no Windows.
//!
//! Bem mais rápida que a captura por GDI, principalmente em telas 1440p/4K,
//! e só entrega imagem quando algo mudou na tela.

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

pub struct Duplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

/// Uma imagem BGRA mapeada da GPU. `pitch` é o tamanho real de cada linha em bytes.
pub struct Mapped<'a> {
    pub bgra: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
}

impl Duplicator {
    /// Abre a tela cujo canto superior esquerdo está em (x, y) na área de trabalho.
    pub fn new(x: i32, y: i32) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            // Procura em todas as placas de vídeo (notebooks com duas GPUs, por exemplo).
            let mut a = 0;
            while let Ok(adapter) = factory.EnumAdapters1(a) {
                a += 1;
                let mut o = 0;
                while let Ok(output) = adapter.EnumOutputs(o) {
                    o += 1;
                    let desc = output.GetDesc()?;
                    let r = desc.DesktopCoordinates;
                    if r.left != x || r.top != y {
                        continue;
                    }
                    // Tela girada (retrato) chega sem girar; nesse caso fica com a captura GDI.
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                        bail!("tela girada");
                    }
                    let adapter: IDXGIAdapter = adapter.cast()?;
                    let (mut device, mut context) = (None, None);
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                    let device = device.context("D3D11CreateDevice sem device")?;
                    let context = context.context("D3D11CreateDevice sem contexto")?;
                    let duplication = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
                    return Ok(Self { device, context, duplication, staging: None });
                }
            }
            bail!("tela não encontrada no DXGI")
        }
    }

    /// Espera até `timeout_ms` por uma imagem nova. `Ok(false)`: nada mudou na tela.
    /// Um erro (ex.: tela de UAC, mudança de resolução) pede para recriar o Duplicator.
    pub fn next_frame(&mut self, timeout_ms: u32, on_frame: impl FnOnce(Mapped)) -> Result<bool> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(false);
                }
                return Err(e.into());
            }
            let result = self.copy_frame(&info, resource, on_frame);
            let _ = self.duplication.ReleaseFrame();
            result
        }
    }

    unsafe fn copy_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
        on_frame: impl FnOnce(Mapped),
    ) -> Result<bool> {
        // Só o mouse se mexeu: a imagem da tela é a mesma.
        if info.LastPresentTime == 0 {
            return Ok(false);
        }
        let texture: ID3D11Texture2D = resource.context("frame sem imagem")?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);

        // Textura de cópia (lida pela CPU), recriada só quando o tamanho muda.
        let staging = match &self.staging {
            Some((t, w, h)) if *w == desc.Width && *h == desc.Height => t.clone(),
            _ => {
                let mut sd = desc;
                sd.BindFlags = 0;
                sd.MiscFlags = 0;
                sd.Usage = D3D11_USAGE_STAGING;
                sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut t = None;
                self.device.CreateTexture2D(&sd, None, Some(&mut t))?;
                let t = t.context("CreateTexture2D falhou")?;
                self.staging = Some((t.clone(), desc.Width, desc.Height));
                t
            }
        };

        let dst: ID3D11Resource = staging.cast()?;
        let src: ID3D11Resource = texture.cast()?;
        self.context.CopyResource(&dst, &src);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let bgra = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
        on_frame(Mapped { bgra, width: desc.Width, height: desc.Height, pitch });
        self.context.Unmap(&dst, 0);
        Ok(true)
    }
}
