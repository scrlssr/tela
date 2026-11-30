//! X11: captura por memória compartilhada (extensão MIT-SHM).
//!
//! O X escreve a imagem direto numa memória dividida com o app, sem copiar tudo
//! pelo socket como o GetImage comum (que o xcap usa). Bem mais rápido em 1080p.

use anyhow::{bail, Context, Result};
use xcb::{shm, x, Xid, XidNew};

pub struct ShmCapture {
    conn: xcb::Connection,
    root: x::Window,
    /// Monitor: retângulo fixo na tela. Janela: o id dela (o tamanho é lido a cada frame).
    target: Target,
    seg: shm::Seg,
    shmid: i32,
    addr: *mut u8,
    capacity: usize,
}

// Usado só pela thread de captura.
unsafe impl Send for ShmCapture {}

enum Target {
    Area { x: i16, y: i16, w: u16, h: u16 },
    Window(x::Window),
}

/// Imagem capturada: BGRX, `pitch` bytes por linha.
pub struct Image<'a> {
    pub bgrx: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
}

impl ShmCapture {
    pub fn monitor(x: i32, y: i32, width: u32, height: u32) -> Result<Self> {
        let target = Target::Area { x: x as i16, y: y as i16, w: width as u16, h: height as u16 };
        Self::open(target)
    }

    /// `id`: o id da janela (o mesmo do xcap no X11).
    pub fn window(id: u32) -> Result<Self> {
        let window = x::Window::new(id);
        Self::open(Target::Window(window))
    }

    fn open(target: Target) -> Result<Self> {
        let (conn, screen) = xcb::Connection::connect_with_extensions(None, &[xcb::Extension::Shm], &[])?;
        let root = conn.get_setup().roots().nth(screen as usize).context("sem tela X11")?.root();
        conn.wait_for_reply(conn.send_request(&shm::QueryVersion {})).context("o X não tem MIT-SHM")?;
        let seg = conn.generate_id();
        let mut this = Self { conn, root, target, seg, shmid: -1, addr: std::ptr::null_mut(), capacity: 0 };
        // Já testa uma captura: se falhar aqui, quem chamou usa o método comum.
        this.capture()?;
        Ok(this)
    }

    /// Garante memória compartilhada de pelo menos `size` bytes.
    fn ensure(&mut self, size: usize) -> Result<()> {
        if size <= self.capacity {
            return Ok(());
        }
        self.release();
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                bail!("shmget falhou");
            }
            let addr = libc::shmat(shmid, std::ptr::null(), 0);
            if addr as isize == -1 {
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                bail!("shmat falhou");
            }
            self.shmid = shmid;
            self.addr = addr as *mut u8;
            self.capacity = size;
            self.seg = self.conn.generate_id();
            let attached = self.conn.send_and_check_request(&shm::Attach { shmseg: self.seg, shmid: shmid as u32, read_only: false });
            // Marca para apagar quando todos soltarem: não sobra lixo se o app fechar à força.
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            attached.context("o X recusou a memória compartilhada")?;
        }
        Ok(())
    }

    fn release(&mut self) {
        if !self.addr.is_null() {
            let _ = self.conn.send_and_check_request(&shm::Detach { shmseg: self.seg });
            unsafe {
                libc::shmdt(self.addr as *const libc::c_void);
            }
            self.addr = std::ptr::null_mut();
            self.capacity = 0;
        }
    }

    /// Retângulo da janela na tela, cortado aos limites da tela.
    fn window_area(&self, window: x::Window) -> Result<(i16, i16, u16, u16)> {
        let geo = self.conn.wait_for_reply(self.conn.send_request(&x::GetGeometry { drawable: x::Drawable::Window(window) }))?;
        let pos = self.conn.wait_for_reply(self.conn.send_request(&x::TranslateCoordinates {
            src_window: window,
            dst_window: self.root,
            src_x: 0,
            src_y: 0,
        }))?;
        let root = self.conn.wait_for_reply(self.conn.send_request(&x::GetGeometry { drawable: x::Drawable::Window(self.root) }))?;
        let (x0, y0) = (pos.dst_x().max(0), pos.dst_y().max(0));
        let x1 = (pos.dst_x() as i32 + geo.width() as i32).min(root.width() as i32);
        let y1 = (pos.dst_y() as i32 + geo.height() as i32).min(root.height() as i32);
        if x1 - (x0 as i32) < 2 || y1 - (y0 as i32) < 2 {
            bail!("janela fora da tela ou minimizada");
        }
        Ok((x0, y0, (x1 - x0 as i32) as u16, (y1 - y0 as i32) as u16))
    }

    pub fn capture(&mut self) -> Result<Image<'_>> {
        // A janela é capturada pela tela (área dela), o que funciona com e sem compositor.
        let (x, y, w, h) = match self.target {
            Target::Area { x, y, w, h } => (x, y, w, h),
            Target::Window(window) => self.window_area(window)?,
        };
        let size = w as usize * h as usize * 4;
        self.ensure(size)?;
        let reply = self.conn.wait_for_reply(self.conn.send_request(&shm::GetImage {
            drawable: x::Drawable::Window(self.root),
            x,
            y,
            width: w,
            height: h,
            plane_mask: u32::MAX,
            format: x::ImageFormat::ZPixmap as u8,
            shmseg: self.seg,
            offset: 0,
        }))?;
        if reply.depth() < 24 {
            bail!("profundidade de cor não suportada: {}", reply.depth());
        }
        let bgrx = unsafe { std::slice::from_raw_parts(self.addr, size) };
        Ok(Image { bgrx, width: w as u32, height: h as u32, pitch: w as usize * 4 })
    }

    /// A janela ainda existe? (Minimizada continua existindo: só não há imagem nova.)
    pub fn window_alive(&self) -> bool {
        match self.target {
            Target::Area { .. } => true,
            Target::Window(window) => {
                self.conn.wait_for_reply(self.conn.send_request(&x::GetWindowAttributes { window })).is_ok()
            }
        }
    }

    #[allow(dead_code)]
    pub fn id(&self) -> u32 {
        match self.target {
            Target::Window(w) => w.resource_id(),
            Target::Area { .. } => 0,
        }
    }
}

/// Uma janela do X11 que dá para compartilhar.
pub struct X11Window {
    pub id: u32,
    pub pid: u32,
    pub app: String,
    pub title: String,
}

/// Lista as janelas sem depender de `_NET_CLIENT_LIST_STACKING` (que o xcap exige e
/// gerenciadores como i3/dwm não têm): usa `_NET_CLIENT_LIST`, ou, sem gerenciador
/// de janelas compatível, as janelas visíveis direto do servidor X.
pub fn list_windows() -> Result<Vec<X11Window>> {
    let (conn, screen) = xcb::Connection::connect(None)?;
    let root = conn.get_setup().roots().nth(screen as usize).context("sem tela X11")?.root();
    let atom = |name: &str| -> Result<x::Atom> {
        Ok(conn.wait_for_reply(conn.send_request(&x::InternAtom { only_if_exists: false, name: name.as_bytes() }))?.atom())
    };
    let (client_list, net_name, utf8, net_pid) =
        (atom("_NET_CLIENT_LIST")?, atom("_NET_WM_NAME")?, atom("UTF8_STRING")?, atom("_NET_WM_PID")?);
    let prop = |window: x::Window, property: x::Atom, r#type: x::Atom| {
        conn.wait_for_reply(conn.send_request(&x::GetProperty {
            delete: false,
            window,
            property,
            r#type,
            long_offset: 0,
            long_length: 4096,
        }))
        .ok()
    };

    let mut windows: Vec<x::Window> =
        prop(root, client_list, x::ATOM_WINDOW).map(|r| r.value::<x::Window>().to_vec()).unwrap_or_default();
    if windows.is_empty() {
        // Sem gerenciador de janelas (ou um que não segue o EWMH): filhas visíveis da raiz.
        let tree = conn.wait_for_reply(conn.send_request(&x::QueryTree { window: root }))?;
        windows = tree
            .children()
            .iter()
            .copied()
            .filter(|&w| {
                conn.wait_for_reply(conn.send_request(&x::GetWindowAttributes { window: w }))
                    .is_ok_and(|a| a.map_state() == x::MapState::Viewable && !a.override_redirect())
            })
            .collect();
    }

    let mut list = Vec::new();
    for window in windows {
        let text = |r: Option<x::GetPropertyReply>| r.map(|r| String::from_utf8_lossy(r.value::<u8>()).trim().to_string());
        let title = text(prop(window, net_name, utf8))
            .filter(|t| !t.is_empty())
            .or_else(|| text(prop(window, x::ATOM_WM_NAME, x::ATOM_ANY)))
            .unwrap_or_default();
        // WM_CLASS = "instância\0Classe\0": a classe é o nome do app.
        let app = prop(window, x::ATOM_WM_CLASS, x::ATOM_STRING)
            .map(|r| {
                let raw = String::from_utf8_lossy(r.value::<u8>()).to_string();
                raw.split('\0').filter(|s| !s.is_empty()).last().unwrap_or_default().to_string()
            })
            .unwrap_or_default();
        let pid = prop(window, net_pid, x::ATOM_CARDINAL).and_then(|r| r.value::<u32>().first().copied()).unwrap_or(0);
        list.push(X11Window { id: window.resource_id(), pid, app, title });
    }
    Ok(list)
}

impl Drop for ShmCapture {
    fn drop(&mut self) {
        self.release();
    }
}
