# VIctory-NVIDIA 1080p — build consolidada

1. Extraia o ZIP em uma pasta nova no Windows.
2. Rode `Get-NVIDIA-DLSS.cmd` uma vez se for usar DLSS. O instalador busca os arquivos da NVIDIA.
3. Abra `Jogar VIctory.cmd`, escolha o modo e indique a pasta da sua cópia do jogo ou o arquivo `game_scarlett_master.exe`.

Pressione Enter para escolher **Qualidade**. O menu também oferece **Equilibrado**, **Desempenho**, **DLAA** e **Desligado**. A saída é de 1920 × 1080. A geração de quadros fica desligada. O lançador abre sem limite fixo de FPS. A taxa em gameplay depende do hardware e da cena.

O menu F1 salva opções de imagem e de FPS. Depois que o jogo gerar um catálogo local, o lançador pode preparar shaders conhecidos e até 32 pipelines antes da próxima abertura. As pastas `cache` e `data` guardam o cache da build e os seus saves.

Para abrir com parâmetros fixos pelo PowerShell:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\play-rtx-1080p.ps1 -Exe 'D:\Games\MinhaCopia' -Dlss balanced -Fps 60
```

Inclui o executável do VIctory, o perfil e os scripts. Use os arquivos da sua própria cópia do jogo. O binário de 64 bits e o perfil vêm do código-fonte no mesmo tag da release, sob GPL-3.0.

[Código-fonte](https://github.com/saturno0001/victory-nvidia-1080p/tree/rtx5060-consolidado-20261128)
