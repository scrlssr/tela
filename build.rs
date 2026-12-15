//! Windows: embute no tela.exe o ícone, as informações de versão e o manifesto.
//!
//! Sem isso o .exe sai "anônimo" (sem produto, descrição, versão nem manifesto), e o
//! antivírus por aprendizado de máquina do Windows Defender pesa isso contra programas
//! que capturam tela, áudio e usam a rede, dando falso positivo.

fn main() {
    println!("cargo:rerun-if-changed=assets/tela.ico");
    println!("cargo:rerun-if-changed=assets/tela.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = env!("CARGO_PKG_VERSION");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/tela.ico")
        .set_manifest_file("assets/tela.manifest")
        .set("ProductName", "tela")
        .set("FileDescription", "tela - peer-to-peer screen sharing")
        .set("InternalName", "tela")
        .set("OriginalFilename", "tela.exe")
        .set("ProductVersion", version)
        .set("FileVersion", version);
    res.compile().expect("falha ao embutir os recursos do Windows (ícone, versão, manifesto)");
}
