# Cross-build do gravecord para Windows (e o AppImage), a partir do Linux

Os scripts, o patch e as bibliotecas de importação ficam aqui. Downloads e o que é compilado a partir deles ficam
em `~/.cache/gravecord-fockytv` (variável `GPUI_SHIM_TOOLS`), nunca no repositório.

```
tools/cross/build-gravecord.sh      # exe do Windows: target/x86_64-pc-windows-gnu/release/gravecord.exe
tools/cross/package-portable.sh     # cópia portátil em gravecord-portable/
cargo xtask sign-portable gravecord-portable  # Cordrust-<versão>-windows-x86_64.zip + .zip.manifest, em ../gravecord-dist
cargo build --release -p gravecord --bin gravecord
# Linux: cargo xtask package-linux --appimage  # cordrust-<versão>-x86_64.AppImage + .zsync + .manifest
```

O `build-gravecord.sh` espera o `vendor/zed` no lugar (commit fixado + `patches/gpui.patch`, como no README do
projeto), baixa o que falta (`fetch-tools.sh`), compila o libvpx na primeira vez (`build-libvpx.sh`) e aplica
sozinho `patches/gpui-runtime-shaders.patch` no `vendor/zed`. O `cargo` de `~/.cargo/bin` precisa vir antes do
`/usr/bin/cargo` do sistema no `PATH` (`PATH="$HOME/.cargo/bin:$PATH"`), com `cargo-zigbuild` instalado.

## Por que não é o build oficial

O projeto fixa a toolchain `1.98.1-x86_64-pc-windows-msvc` e compila no Windows com as build tools da Microsoft.
Aqui o alvo é `x86_64-pc-windows-gnu`, com o zig como compilador de C/C++ e linker (via `cargo-zigbuild`) e o Rust
estável do host.

## O que está aqui

| Arquivo | O que é |
| - | - |
| `fetch-tools.sh` | baixa o zig 0.17.1 (ziglang.org), o nasm 3.02 (pacote do Arch, desempacotado sem root) e a `SDL2.dll` 2.32.10 (release da SDL), cada um conferido por SHA-256 |
| `build-libvpx.sh` | compila o decoder VP8 do libvpx 1.17.0 como biblioteca estática para o alvo (zig + nasm); o tarball é conferido por SHA-256 |
| `build-gravecord.sh` | o build do exe |
| `package-portable.sh` | monta a cópia portátil, com o `LEIA-ME.txt` |
| `patches/gpui-runtime-shaders.patch` | ver abaixo |
| `compat-libs/libWebView2Loader.dll.a` | import lib GNU do loader do WebView2, gerada com `llvm-dlltool` a partir de `webview2.def` |
| `compat-libs/ViGEmClient.dll` | cria o controle virtual no Windows (MIT, licença ao lado); compilada por `packaging/windows-gamepad-runtimes.ps1` |
| `compat-libs/WebView2Loader.dll` | o loader do WebView2 (redistribuível da Microsoft, do crate `webview2-com-sys`), que vai ao lado do exe |

## O que o build faz diferente do oficial

1. **Alvo GNU, não MSVC.** O exe importa só DLLs do sistema e o `WebView2Loader.dll`, sem runtime do MinGW. O
   oficial tem o loader do WebView2 linkado estaticamente; este carrega a DLL ao lado.
2. **Shaders em tempo de execução.** Em release, o `gpui_windows` compila os HLSL com o `fxc.exe` no build, que
   não roda aqui. O build liga `debug-assertions` só para esse crate, e o renderer compila os shaders quando o
   app abre, pelo `d3dcompiler_47.dll` do Windows. O patch faz esse caminho compilar o fonte embutido no crate em
   vez de ler um caminho absoluto gravado no build. É o mesmo compilador do `fxc.exe`, com a mesma otimização.
3. **VP8 via libvpx estático.** Lives do FockyTV cujo publicador só tem VP8 são decodificadas pelo libvpx
   (`crates/dc-media/src/decode/vp8.rs`). O `dc-media/build.rs` linka o `libvpx.a` de `VPX_LIB_DIR`, que o
   `build-gravecord.sh` aponta para `~/.cache/gravecord-fockytv/libvpx/lib`. No Linux ele usa o libvpx do sistema
   (pkg-config). O libvpx usa as threads Win32 dele (`HAVE_PTHREAD_H 0`), então o exe não depende de DLL nova.
4. **`openh264` com o nasm baixado.** Sem nasm, ele compilaria sem assembly (mais lento).

## Publicar

O release leva os arquivos do Linux (`.AppImage`, `.zsync` e `.manifest`) e os do Windows: o `.zip` e o
`.zip.manifest`. Sem o `.zip.manifest`, as cópias do Windows acusam erro na checagem e não se atualizam. A versão em
`app/Cargo.toml` precisa ter subido: ninguém recebe um release com o número que já tem.

## Pass the Controller

O `package-portable.sh` põe a `SDL2.dll` e a `ViGEmClient.dll` no pacote, e o
`sign-portable` recusa um pacote sem elas. O Windows que hospeda o controle
precisa do driver ViGEmBus instalado separadamente.
No Linux, o anfitrião precisa ter acesso a `/dev/uinput` e o convidado precisa
do runtime SDL2 para capturar o controle físico.

O recurso exige uma tela no ar pelo P2PShare, ou uma live ativa em um servidor
FockyTV que aceite o papel `controller`, como o Insider. O anfitrião habilita o gamepad na barra da
chamada, o espectador solicita ao lado do botão de convite e ambos comparam
o código antes de o anfitrião autorizar.
