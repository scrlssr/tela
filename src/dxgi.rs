//! Captura de tela pela GPU (DXGI Desktop Duplication), só no Windows.
//!
//! Bem mais rápida que a captura por GDI, principalmente em telas 1440p/4K,
//! e só entrega imagem quando algo mudou na tela.
//!
//! O DXGI NÃO desenha o cursor na imagem: ele informa a posição e o formato do cursor
//! à parte. Quando "Mostrar cursor" está ligado, o cursor é desenhado aqui por cima.

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ_WRITE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

pub struct Duplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pointer: Pointer,
}

/// Último estado conhecido do cursor. O DXGI só manda o formato quando ele muda,
/// então é guardado aqui (mesmo com o cursor desligado, para estar certo ao ligar).
#[derive(Default)]
struct Pointer {
    shape: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    /// Canto superior esquerdo da imagem do cursor, relativo a esta tela.
    x: i32,
    y: i32,
    visible: bool,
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
                    return Ok(Self { device, context, duplication, staging: None, pointer: Pointer::default() });
                }
            }
            bail!("tela não encontrada no DXGI")
        }
    }

    /// Espera até `timeout_ms` por uma imagem nova. `Ok(false)`: nada mudou na tela.
    /// `cursor`: desenha o cursor na imagem (e o movimento do mouse conta como mudança).
    /// Um erro (ex.: tela de UAC, mudança de resolução) pede para recriar o Duplicator.
    pub fn next_frame(&mut self, timeout_ms: u32, cursor: bool, on_frame: impl FnOnce(Mapped)) -> Result<bool> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(false);
                }
                return Err(e.into());
            }
            self.update_pointer(&info);
            let result = self.copy_frame(&info, resource, cursor, on_frame);
            let _ = self.duplication.ReleaseFrame();
            result
        }
    }

    /// Lê a posição e, se mudou, o formato do cursor que vieram com este frame.
    unsafe fn update_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.LastMouseUpdateTime != 0 {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            self.pointer.x = info.PointerPosition.Position.x;
            self.pointer.y = info.PointerPosition.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            let p = &mut self.pointer;
            p.shape.resize(info.PointerShapeBufferSize as usize, 0);
            let mut required = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            if self
                .duplication
                .GetFramePointerShape(p.shape.len() as u32, p.shape.as_mut_ptr().cast(), &mut required, &mut shape_info)
                .is_ok()
            {
                p.info = shape_info;
            } else {
                p.shape.clear();
            }
        }
    }

    unsafe fn copy_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
        cursor: bool,
        on_frame: impl FnOnce(Mapped),
    ) -> Result<bool> {
        // Só o mouse se mexeu: a imagem da tela é a mesma. Com o cursor ligado, isso
        // também é uma imagem nova (o cursor está em outro lugar).
        let mouse_moved = cursor && info.LastMouseUpdateTime != 0;
        if info.LastPresentTime == 0 && !mouse_moved {
            return Ok(false);
        }
        let texture: ID3D11Texture2D = resource.context("frame sem imagem")?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);

        // Textura de cópia (lida pela CPU, e escrita para desenhar o cursor),
        // recriada só quando o tamanho muda.
        let staging = match &self.staging {
            Some((t, w, h)) if *w == desc.Width && *h == desc.Height => t.clone(),
            _ => {
                let mut sd = desc;
                sd.BindFlags = 0;
                sd.MiscFlags = 0;
                sd.Usage = D3D11_USAGE_STAGING;
                sd.CPUAccessFlags = (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32;
                let mut t = None;
                self.device.CreateTexture2D(&sd, None, Some(&mut t))?;
                let t = t.context("CreateTexture2D falhou")?;
                self.staging = Some((t.clone(), desc.Width, desc.Height));
                t
            }
        };

        // A imagem da tela é copiada inteira a cada frame, então o cursor desenhado
        // no frame anterior nunca "suja" o próximo.
        let dst: ID3D11Resource = staging.cast()?;
        let src: ID3D11Resource = texture.cast()?;
        self.context.CopyResource(&dst, &src);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context.Map(&dst, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let bgra = std::slice::from_raw_parts_mut(mapped.pData as *mut u8, pitch * desc.Height as usize);
        if cursor && self.pointer.visible {
            draw_pointer(&self.pointer, bgra, desc.Width as i32, desc.Height as i32, pitch);
        }
        on_frame(Mapped { bgra, width: desc.Width, height: desc.Height, pitch });
        self.context.Unmap(&dst, 0);
        Ok(true)
    }
}

/// Desenha o cursor na imagem BGRA, nos três formatos que o Windows usa.
fn draw_pointer(p: &Pointer, img: &mut [u8], w: i32, h: i32, pitch: usize) {
    let info = &p.info;
    let kind = info.Type as i32;
    let shape_pitch = info.Pitch as usize;
    // Monocromático: a altura informada inclui as duas máscaras (AND em cima, XOR embaixo).
    let ch = if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 { info.Height / 2 } else { info.Height } as i32;
    let cw = info.Width as i32;
    if p.shape.is_empty() || cw == 0 || ch == 0 {
        return;
    }
    for sy in 0..ch {
        let y = p.y + sy;
        if y < 0 || y >= h {
            continue;
        }
        for sx in 0..cw {
            let x = p.x + sx;
            if x < 0 || x >= w {
                continue;
            }
            let d = y as usize * pitch + x as usize * 4;
            let Some(dst) = img.get_mut(d..d + 3) else { continue };
            if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
                let byte = sx as usize / 8;
                let bit = 0x80u8 >> (sx % 8);
                let and_row = sy as usize * shape_pitch;
                let xor_row = (sy + ch) as usize * shape_pitch;
                let (Some(&and), Some(&xor)) = (p.shape.get(and_row + byte), p.shape.get(xor_row + byte)) else { continue };
                let and = if and & bit != 0 { 0xFF } else { 0x00 };
                let xor = if xor & bit != 0 { 0xFF } else { 0x00 };
                for c in dst.iter_mut() {
                    *c = (*c & and) ^ xor;
                }
                continue;
            }
            let s = sy as usize * shape_pitch + sx as usize * 4;
            let Some(src) = p.shape.get(s..s + 4) else { continue };
            if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
                // BGRA com transparência.
                let a = src[3] as u32;
                for i in 0..3 {
                    dst[i] = ((src[i] as u32 * a + dst[i] as u32 * (255 - a)) / 255) as u8;
                }
            } else if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
                // Alfa 0: a cor substitui o pixel. Alfa 0xFF: a cor é aplicada com XOR.
                if src[3] == 0 {
                    dst.copy_from_slice(&src[..3]);
                } else {
                    for i in 0..3 {
                        dst[i] ^= src[i];
                    }
                }
            }
        }
    }
}
