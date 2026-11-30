# tela

Compartilhamento de tela P2P em Rust: **vários espectadores**, **áudio** e **720p a 30 fps**. Não usa servidor próprio, e todo o tráfego é criptografado e autenticado por chave pública.

## Como usar

```bash
cargo run --release
```

**Quem transmite:**
1. Abre a aba **Transmitir minha tela**.
2. Cola o ID de cada espectador na lista, um por linha.
3. Escolhe a fonte de áudio e clica em **Iniciar transmissão**.
4. Manda o próprio ID (botão **Copiar**) para os espectadores.

A lista pode ser editada durante a transmissão. Quem é removido dela é desconectado na hora.

**Quem assiste:**
1. Abre a aba **Assistir alguém**.
2. Manda o próprio ID para quem vai transmitir.
3. Cola o ID dessa pessoa e clica em **Assistir**. Volume e mudo ficam ao lado.

## Como funciona

| Parte | Tecnologia |
|---|---|
| Conexão | iroh (QUIC + TLS 1.3, hole punching, ID = chave pública) |
| Vídeo | `xcap` → H.264 (`openh264`, modo screen content, 2,5 Mbps) → stream QUIC confiável |
| Áudio | `cpal` → Opus 96 kbps a 48 kHz → datagramas QUIC (não confiáveis, sem atraso) |
| Interface | `egui` / `eframe` |

- **Um encoder, vários espectadores:** cada frame é codificado uma vez e distribuído a todos.
- **Quem entra no meio** recebe a imagem a partir de um keyframe, pedido na hora.
- **Espectador com internet lenta** não atrasa os outros: os pacotes antigos dele são descartados e ele volta pelo próximo keyframe.
- A captura e o encoder rodam em threads separadas. Sem ninguém assistindo, nada é capturado.

## Segurança

- Tudo vai criptografado de ponta a ponta (QUIC/TLS 1.3).
- **O ID é a chave pública.** Só entra quem está na lista e prova ter a chave privada correspondente.
- Chaves novas a cada execução, então IDs antigos não servem pra nada.
- Limite de 8 MB por pacote contra alocações maliciosas.

O iroh usa servidores públicos da n0 para descobrir endereços e como relay quando a conexão direta falha. Eles só veem pacotes criptografados. Dá pra hospedar seu próprio `iroh-relay`.

## Limite de espectadores

É P2P: quem transmite envia uma cópia para cada espectador, cerca de **2,6 Mbps por pessoa** (vídeo + áudio).

| Upload de quem transmite | Espectadores |
|---|---|
| 10 Mbps | ~3 |
| 20 Mbps | ~6 |
| 50 Mbps | ~15 |

Para reduzir, diminua `BITRATE_BPS` em `video.rs`.

## Áudio por sistema

- **Windows:** "Som do computador" captura o que está tocando (loopback WASAPI).
- **Linux:** escolha "Microfone" e, no `pavucontrol`, defina o *monitor* da saída como entrada padrão para capturar o som do sistema.
- **macOS:** não há captura do som do sistema sem um dispositivo virtual como o [BlackHole](https://github.com/ExistentialAudio/BlackHole). Defina-o como entrada padrão.

## Requisitos para compilar

- Compilador C e **CMake** (o `openh264` e o `opus` compilam as bibliotecas C).
- **Linux:** `libasound2-dev` (ALSA) e as dependências do eframe (`libxkbcommon-dev`, `libgl1-mesa-dev` etc.).
- **macOS:** dê permissão de "Gravação de Tela" e de "Microfone" ao app ou ao terminal.
- **Linux/Wayland:** a captura de tela do `xcap` é limitada. Prefira X11.

## Limites conhecidos

- Só o monitor principal.
- Áudio e vídeo não têm sincronização explícita. Os dois têm baixa latência, mas pode haver uma pequena defasagem.
- O `xcap` captura por cópia de tela. Em máquinas fracas ou telas 4K, pode não chegar a 30 fps reais.
