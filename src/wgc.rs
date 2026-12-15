//! Captura de UMA janela pela GPU (Windows Graphics Capture, Windows 10 1903+).
//!
//! É o que Discord e OBS usam para compartilhar um app: rápido, funciona com
//! jogos e navegadores, e captura a janela mesmo com outras janelas por cima.

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::dxgi::Mapped;

pub struct WindowCapture {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    d3d: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    cursor: bool,
    size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

// Usado só pela thread de captura.
unsafe impl Send for WindowCapture {}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// O id de janela do xcap é o HWND.
pub fn hwnd(id: u32) -> HWND {
    HWND(id as usize as *mut core::ffi::c_void)
}

pub fn window_exists(id: u32) -> bool {
    unsafe { IsWindow(Some(hwnd(id))).as_bool() }
}

impl WindowCapture {
    pub fn new(window_id: u32) -> Result<Self> {
        let hwnd = hwnd(window_id);
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.context("sem device D3D11")?;
            let context = context.context("sem contexto D3D11")?;
            let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;

            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd)?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, FORMAT, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(true); // ajustado a cada frame em next_frame
            // Sem a borda amarela (Windows 11; no 10 a borda é obrigatória e isto falha).
            let _ = session.SetIsBorderRequired(false);
            session.StartCapture()?;
            Ok(Self { hwnd, device, context, d3d, pool, session, cursor: true, size, staging: None })
        }
    }

    /// Espera até `wait_ms` por uma imagem nova. `Ok(false)`: nada novo (janela parada
    /// ou minimizada). Erro: a janela foi fechada.
    /// `cursor`: o Windows desenha o cursor na imagem (pode mudar durante a transmissão).
    pub fn next_frame(&mut self, wait_ms: u32, cursor: bool, on_frame: impl FnOnce(Mapped)) -> Result<bool> {
        if cursor != self.cursor {
            let _ = self.session.SetIsCursorCaptureEnabled(cursor);
            self.cursor = cursor;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms as u64);
        loop {
            if !unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
                bail!("janela fechada");
            }
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                // A janela mudou de tamanho: recria o pool no tamanho novo.
                let content = frame.ContentSize()?;
                if content.Width != self.size.Width || content.Height != self.size.Height {
                    self.size = content;
                    self.pool.Recreate(&self.d3d, FORMAT, 2, content)?;
                }
                let surface = frame.Surface()?;
                let texture: ID3D11Texture2D = unsafe { surface.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
                return unsafe { self.copy(&texture, content, on_frame) };
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    unsafe fn copy(&mut self, texture: &ID3D11Texture2D, content: SizeInt32, on_frame: impl FnOnce(Mapped)) -> Result<bool> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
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
        // Só a área com conteúdo (logo após um redimensionamento a textura pode ser maior).
        let width = (content.Width.max(2) as u32).min(desc.Width);
        let height = (content.Height.max(2) as u32).min(desc.Height);
        let bgra = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
        on_frame(Mapped { bgra, width, height, pitch });
        self.context.Unmap(&dst, 0);
        Ok(true)
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        // Sem Close, o Windows pode manter a captura (e os buffers dela) viva depois
        // de trocar de app, já que o sistema guarda as próprias referências à sessão.
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
