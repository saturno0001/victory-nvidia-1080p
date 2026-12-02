# VIctory-NVIDIA 1080p — atualização de buffers e alvos

1. Extraia o ZIP em uma pasta nova no Windows.
2. Rode `Get-NVIDIA-DLSS.cmd` uma vez se for usar DLSS. O instalador busca os arquivos da NVIDIA.
3. Abra `Jogar VIctory.cmd`, escolha o modo e indique a pasta da sua cópia do jogo ou o arquivo `game_scarlett_master.exe`.

Pressione Enter para escolher **Qualidade**. O menu também oferece **Equilibrado**, **Desempenho**, **DLAA** e **Desligado**. A saída é de 1920 × 1080. A geração de quadros fica desligada. O lançador abre sem limite fixo de FPS. A taxa em gameplay depende do hardware e da cena.

O menu F1 salva as opções de imagem e de FPS. Na primeira abertura, o VIctory registra os shaders e pipelines encontrados. Depois, prepara o catálogo disponível antes de abrir o jogo e reutiliza as entradas compatíveis. O primeiro preparo completo pode levar dezenas de minutos. As pastas `cache` e `data` guardam o catálogo e os seus saves.

O perfil usa uma reserva de 2 GiB para os alvos de renderização e prioriza as texturas em uso nos materiais testados. Nesta atualização, o VIctory preserva os alvos originais ao retomar listas de comandos, reduz alocações temporárias e evita tomar a trava das escritas da GPU quando a lista está vazia. Na versão anterior das texturas, a cozinha ficou em cerca de 22 FPS na RTX 5060 de 8 GB com 16 GB de RAM.

Para abrir com parâmetros fixos pelo PowerShell:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\play-rtx-1080p.ps1 -Exe 'D:\Games\MinhaCopia' -Dlss balanced -Fps 60
```

Depois de gerar um catálogo, acrescente `-SomentePreparo` para preparar o cache com o jogo fechado.

Inclui o executável do VIctory, o perfil e os scripts. Use os arquivos da sua própria cópia do jogo. O binário de 64 bits e o perfil vêm do código-fonte no mesmo tag da release, sob GPL-3.0.

[Código-fonte](https://github.com/saturno0001/victory-nvidia-1080p/tree/rtx5060-buffers-20261201)
