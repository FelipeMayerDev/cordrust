#!/usr/bin/env bash
# Assembles a portable Cordrust (gravecord + FockyTV) from the cross-built exe, in the layout the project's own `cargo xtask package` uses:
# cordrust.exe next to an app\assets folder. It adds what this build needs besides that:
#
#   WebView2Loader.dll   the GNU build loads the WebView2 loader as a DLL; the MSVC build has it linked in
#   app\assets\native\gamepad   SDL2.dll and ViGEmClient.dll, which the shared controller loads
#   LEIA-ME.txt          what this copy is, how to run it, what it does not do yet
#
#   package-portable.sh [out-dir]
#
# The out dir is replaced. The default is <repo>/gravecord-portable, which is not tracked (it is in .git/info/exclude).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../.." && pwd)}"
OUT="${1:-$REPO/gravecord-portable}"
EXE="${CARGO_TARGET_DIR:-$REPO/target}/x86_64-pc-windows-gnu/release/cordrust.exe"
ASSETS="$REPO/app/assets"
TOOLS="${GPUI_SHIM_TOOLS:-$HOME/.cache/gravecord-fockytv}"

[ -f "$TOOLS/sdl2/SDL2.dll" ] || "$HERE/fetch-tools.sh"
[ -f "$EXE" ] || { echo "package-portable.sh: no $EXE (build first: build-gravecord.sh)" >&2; exit 2; }
[ -d "$ASSETS" ] || { echo "package-portable.sh: no $ASSETS" >&2; exit 2; }
case "$OUT" in
    "$REPO/target"*|/|"$HOME"|"$HOME/Projects") echo "package-portable.sh: refusing to replace $OUT" >&2; exit 2 ;;
esac

# The build stamps the commit it was made from; the copy says which, as the app's own settings page would.
COMMIT=$(git -C "$REPO" rev-parse --short HEAD)
DIRTY=$(git -C "$REPO" status --porcelain | grep -q . && echo ", with local changes" || echo "")

rm -rf "$OUT"
mkdir -p "$OUT/app"
cp "$EXE" "$OUT/cordrust.exe"
cp -r "$ASSETS" "$OUT/app/assets"
cp "$HERE/compat-libs/WebView2Loader.dll" "$OUT/WebView2Loader.dll"
GAMEPAD="$OUT/app/assets/native/gamepad"
mkdir -p "$GAMEPAD"
cp "$TOOLS/sdl2/SDL2.dll" "$TOOLS/sdl2/README-SDL.txt" "$GAMEPAD/"
cp "$HERE/compat-libs/ViGEmClient.dll" "$HERE/compat-libs/LICENSE-ViGEmClient.txt" "$GAMEPAD/"
cp "$REPO/LICENSE" "$REPO/NOTICE" "$OUT/"

cat > "$OUT/LEIA-ME.txt" <<EOF
Cordrust $COMMIT$DIRTY, com o plugin FockyTV
Baseado no gravecord de LoreanXavier: https://github.com/LoreanXavier/gravecord (GPLv3, veja o NOTICE).
Correcoes de 28/11/2026: compartilhamento de tela no Windows (erro 10054 do socket UDP), live sem som
(a oferta so anuncia audio quando o compartilhamento tem som), audio da live em estereo, servidor
insider como padrao e soundboard da live.
Correcoes de 29/11/2026: tag [FTV] ao lado de quem usa o FockyTV na lista da call (roxa = insider) e
prioridade de GPU alta durante o Go Live (menos quadros perdidos com um jogo usando a placa).
Correcoes de 30/11/2026: o Go Live vai so para o FockyTV (de qualquer rede), o Cordrust assiste lives do
FockyTV (H.264 e VP8), e janelas menores que a resolucao escolhida saem no proprio tamanho.
P2P (ligado por padrao, desliga em Configuracoes > Plugins > FockyTV): ate 3 espectadores com o plugin
recebem a live direto de voce; os outros e o site continuam pelo servidor. Qualidade e camera lenta
da live no FockyTV corrigidas.

Como usar
  1. Copie esta pasta inteira para o Windows. O cordrust.exe precisa estar ao lado da pasta app e do
     WebView2Loader.dll.
  2. Abra cordrust.exe. É uma cópia portátil: não se instala nem cria atalho. Quando sai versão nova ela
     avisa, e o botão "Update Ready!" na barra de título troca os arquivos e reabre o app.
     Não assinado: o SmartScreen pode avisar ("Mais informações" > "Executar assim mesmo").
  3. O FockyTV vem ligado, no servidor insider e com P2P (Configurações > Cordrust > Plugins > FockyTV).
     Trocar para main e reiniciar volta ao servidor estável.
  4. Entre num canal de voz de um servidor e comece um Go Live normal.

O que acontece com o FockyTV ligado
  - O Go Live vai so para o FockyTV, como no plugin do Vencord: quem tem o plugin no Discord/Vesktop, o
    Cordrust e o site veem a live; quem usa o Discord sem o plugin nao ve.
  - As lives do FockyTV de quem esta na call aparecem como Go Live aqui no Cordrust: clique para assistir.
  - Funciona tambem de fora da rede do servidor (a live vai direto ao LiveKit do FockyTV).
  - Quatro segundos depois, o bot do FockyTV avisa no chat do canal de voz (so em servidor; chamada em DM nao
    tem aviso). Parar o Go Live encerra a live e apaga o aviso.
  - Trocar a qualidade ou a tela no meio do Go Live mantem a live no FockyTV.

P2PShare (desligado por padrao, em Configuracoes > Plugins)
  - Os botoes de tela e camera passam a compartilhar direto entre os PCs, sem servidor. Os dois lados precisam
    do Cordrust com o P2PShare ligado, e veem o IP um do outro.

Controle compartilhado
  - Com a tela no ar pelo FockyTV ou pelo P2PShare, o botao de controle na barra da chamada deixa um
    espectador jogar com voce. O PC de quem transmite precisa do driver ViGEmBus:
    https://github.com/nefarius/ViGEmBus/releases

Soundboard (insider)
  - No insider com o plugin ligado, os sons de todos os servidores abrem no soundboard do cliente.
  - Um som que voce toca vai para quem assiste a live, e toca aqui; nao vai para os outros da call do Discord
    (igual ao plugin original no insider).
  - Um som que um espectador dispara na live toca na sua call, se o membro estiver nela e audivel; no maximo
    um som por segundo, de cada membro.
  - Nao rode Vesktop com o plugin e o Cordrust na mesma call ao mesmo tempo: os dois entram na sala da live
    com o mesmo nick e se expulsam em turnos.

O que ainda nao esta como no plugin do Vencord
  - Nao tem camera, musica da call, watch party, anotacoes, GitHub nem Jira.

Esta copia e um experimento: o Cordrust e um cliente nao oficial, contra os termos do Discord. Use por sua
conta e risco. O login fica no Gerenciador de Credenciais do Windows.
EOF

echo "portable: $OUT"
du -sh "$OUT" | cut -f1
