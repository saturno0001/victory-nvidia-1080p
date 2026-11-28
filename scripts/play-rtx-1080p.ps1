[CmdletBinding()]
param(
    [string]$Exe,
    [string]$Runner,
    [ValidateSet('quality', 'balanced', 'performance', 'dlaa', 'off')]
    [string]$Dlss,
    [ValidateRange(1, 1000)]
    [int]$Fps,
    [switch]$Retomar,
    [switch]$SomentePreparo
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
foreach ($item in Get-ChildItem Env:VICTORY_*) {
    if ($item.Name -notin 'VICTORY_GAME_DIR','VICTORY_STREAMLINE_DIR') {
        [Environment]::SetEnvironmentVariable($item.Name, $null, 'Process')
    }
}
$menuFile = Join-Path $root 'opcoes-f1.txt'
$saved = @{}
if (Test-Path -LiteralPath $menuFile) {
    foreach ($line in Get-Content -LiteralPath $menuFile) {
        if ($line -match '^(VICTORY_[A-Z0-9_]+)=(.*)$') { $saved[$Matches[1]] = $Matches[2] }
    }
}
if (-not $Dlss -and $Retomar -and $saved.VICTORY_MENU_DLSS -in 'quality','balanced','performance','dlaa','off') {
    $Dlss = $saved.VICTORY_MENU_DLSS
}
$defaultDlss = if ($saved.VICTORY_MENU_DLSS -in 'quality','balanced','performance','dlaa','off') {
    $saved.VICTORY_MENU_DLSS
} else { 'quality' }

if (-not $Dlss) {
    $modes = @{'1' = 'quality'; '2' = 'balanced'; '3' = 'performance'; '4' = 'dlaa'; '5' = 'off'}
    Write-Host 'Escolha o modo de imagem em 1920 x 1080'
    Write-Host '  1  DLSS Qualidade (padrao)'
    Write-Host '  2  DLSS Equilibrado'
    Write-Host '  3  DLSS Desempenho'
    Write-Host '  4  DLAA'
    Write-Host '  5  DLSS Desligado'
    do {
        $choice = (Read-Host "Modo [$defaultDlss] ou Q para sair").Trim()
        if ($choice -eq 'q') { exit 0 }
        $Dlss = if ($choice) { $modes[$choice] } else { $defaultDlss }
        if (-not $Dlss) { Write-Host 'Escolha um numero de 1 a 5.' }
    } until ($Dlss)
}

if (-not $Exe -and $env:VICTORY_GAME_DIR) {
    $Exe = Join-Path $env:VICTORY_GAME_DIR 'game_scarlett_master.exe'
}
if (-not $Exe) {
    $beside = Join-Path $root 'game_scarlett_master.exe'
    if (Test-Path -LiteralPath $beside -PathType Leaf) {
        $Exe = $beside
    } else {
        $Exe = (Read-Host 'Cole o caminho da pasta do jogo ou do game_scarlett_master.exe').Trim().Trim('"').Trim("'")
        if (-not $Exe) { exit 0 }
    }
}
if (Test-Path -LiteralPath $Exe -PathType Container) {
    $Exe = Join-Path $Exe 'game_scarlett_master.exe'
}
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "Executavel do jogo ausente em $Exe" }
$title = (Resolve-Path -LiteralPath $Exe).Path

if (-not $Runner) {
    $Runner = Join-Path $root 'victory.exe'
    if (-not (Test-Path -LiteralPath $Runner -PathType Leaf)) {
        $Runner = Join-Path $root 'target/release/victory.exe'
        if (-not (Test-Path -LiteralPath $Runner -PathType Leaf)) {
            Push-Location -LiteralPath $root
            try {
                cargo build --release --locked -p victory --features diagnostics
                if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            } finally {
                Pop-Location
            }
        }
    }
}
$runnerPath = (Resolve-Path -LiteralPath $Runner).Path

if ($Dlss -ne 'off') {
    if (-not $env:VICTORY_STREAMLINE_DIR) {
        $env:VICTORY_STREAMLINE_DIR = Join-Path $root 'nvidia-sdk/Streamline/bin/x64'
    }
    foreach ($dll in 'sl.interposer.dll', 'sl.dlss.dll', 'nvngx_dlss.dll') {
        if (-not (Test-Path -LiteralPath (Join-Path $env:VICTORY_STREAMLINE_DIR $dll) -PathType Leaf)) {
            throw 'DLSS indisponivel. Execute Get-NVIDIA-DLSS.cmd na pasta do pacote e tente novamente.'
        }
    }
}

$profile = @{
    VICTORY_CONSOLE = 'series-s'
    VICTORY_OUTPUT = ''
    VICTORY_UPSCALER = ''
    VICTORY_RENDER_SCALE = ''
    VICTORY_HAIR = '1'
    VICTORY_AMBIENT = '0.8'
    VICTORY_NATIVE_1080P = '0'
    VICTORY_NATIVE_1440P = '0'
    VICTORY_RENDER_1080P = '0'
    VICTORY_DISPLAY_MODE = '1920x1080'
    VICTORY_FRAMEGEN = '0'
    VICTORY_FRAMEGEN_X = '0'
    VICTORY_AMBIENT_ONCE = '0'
    VICTORY_AMBIENT_AIR = '1.5'
    VICTORY_AMBIENT_SPECULAR = '1'
    VICTORY_LEAVE_OUT = ''
    VICTORY_ALIAS_DIRECT_COPY = '1'
    VICTORY_CARD_AWAKE = '1'
    VICTORY_CARD_BUFFERS_MB = '1536'
    VICTORY_CARD_BUFFERS_MIN_KB = '256'
    VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_CARD_ROOM_FOR_TARGETS_MB = '3072'
    VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS = '20000'
    VICTORY_CARD_SMALL_BYTES = '163840,3072,52,32772@0x97cbc80c0'
    VICTORY_CARD_STEPS = '2'
    VICTORY_CARD_WINDOWS_MB = '256'
    VICTORY_DEFRAG_KEEP_FLOW = '1'
    VICTORY_DSTORAGE_STAGING_MB = '128'
    VICTORY_EARLY_DEPTH = '1'
    VICTORY_FIX_EMPTY_QUEUE = '1'
    VICTORY_HEAP_SYNC_AT_SUBMIT = '1'
    VICTORY_HEAP_SYNC_FIRST = '1'
    VICTORY_HOST_WAVE = '32'
    VICTORY_INDEXED_ROOT_SRV_DIGESTS = 'd4704d1fbb221369900de60c0fb774ab'
    VICTORY_INDIRECT_BATCH = '2'
    VICTORY_INDIRECT_CARD_BUDGET = '1'
    VICTORY_INDIRECT_WINDOW = '1'
    VICTORY_JOIN_COPIES = '1'
    VICTORY_JOIN_PARTS = '8'
    VICTORY_LEVELS_HEAP_MB = '16'
    VICTORY_LEVELS_MIN_KB = '1024'
    VICTORY_LIBRARY_STORE_LATER = '1'
    VICTORY_LIST_IDLE_TRIM_S = '10'
    VICTORY_MAP_THREADS = '1'
    VICTORY_PIPELINE_BOOK = '1'
    VICTORY_PRELUDE_UPLOADS = '1'
    VICTORY_RELAY = '2'
    VICTORY_RELAY_COPY = '1'
    VICTORY_REUSE_WRITE_WATCH = '1'
    VICTORY_SEND_SPARE_MB = '128'
    VICTORY_SHADER_OPT = '63'
    VICTORY_SHOW_AFTER = '1'
    VICTORY_SHOW_NEW_LATER = '1'
    VICTORY_SOFT_VIEWS = 'copies'
    VICTORY_SPANS_QUICK = '1'
    VICTORY_STAGING_IDLE_MS = '2000'
    VICTORY_SYNC_FINE = '1'
    VICTORY_SYNC_IN_PLACE = '1'
    VICTORY_TABLED_REREAD = '1'
    VICTORY_TEXTURE_DIGEST = 'xxh3'
    VICTORY_TEXTURE_GUARD = '1'
    VICTORY_TEXTURE_NO_WAIT = '1'
    VICTORY_TEXTURE_POOL = '1'
    VICTORY_TEXTURE_ROOM_PERCENT = '90'
    VICTORY_TEXTURE_STAGE_MB = '16'
    VICTORY_TEXTURE_STAGE_MS = '16'
    VICTORY_THIN = '1'
    VICTORY_UPLOAD_AHEAD = '1'
    VICTORY_WC_NO_BACK = '1'
    VICTORY_WC_NO_BACK_MIN_KB = '1024'
    VICTORY_WIDE_BACK = '1'
    VICTORY_WINDOW_IDLE_MS = '2000'
    VICTORY_AB = ''
    VICTORY_ASYNC_SUBMIT = '0'
    VICTORY_CARD_COMPARE_TIMING = '0'
    VICTORY_CARD_REHASH_BATCH = '0'
    VICTORY_CARD_VIEW_STRIDES = '0'
    VICTORY_D3D12_BACKGROUND = '0'
    VICTORY_EARLY_TEXTURES_MS = '0'
    VICTORY_FAULT_UNLOCKED = '0'
    VICTORY_FLAT_PAGE_REUSE_DIGESTS = ''
    VICTORY_GPU_TIMING_BINDINGS = '0'
    VICTORY_GPU_TIMING_RELAY = '0'
    VICTORY_HEAP_SWEEP_UNION = '0'
    VICTORY_INDIRECT_BATCH_FAST = '0'
    VICTORY_INDIRECT_BUDGET_COPY = '0'
    VICTORY_INDIRECT_MERGE = '0'
    VICTORY_LEVELS_ON_DEMAND = '0'
    VICTORY_MEMORY_MAP = '0'
    VICTORY_NV_CLOCK_SHADER = ''
    VICTORY_PACKED_MESH_INDIRECT = '0'
    VICTORY_PIX_EVENT_RUNTIME = ''
    VICTORY_PLACED_COPY_SCOPED = '0'
    VICTORY_PLACED_ORDER = '0'
    VICTORY_POOL_SMALL = '0'
    VICTORY_PORT_CBV = '0'
    VICTORY_PORT_CONSTANTS = '0'
    VICTORY_QUEUE_HOST_TEXTURES = '0'
    VICTORY_RELEASE_SPARE_AFTER_SUBMIT = '0'
    VICTORY_RIPE_BLOCKS = '0'
    VICTORY_SCRATCH_PRESSURE_KEEP_MB = '64'
    VICTORY_TEXTURE_SWEEP_FAST = '1'
    VICTORY_SHADER_WIDE_DIGESTS = ''
    VICTORY_TEXTURE_CATCHUP = '0'
    VICTORY_TICKET_LEADER = '0'
    VICTORY_FRAME_INTERVAL_MS = ''
    VICTORY_KEYS = ''
    VICTORY_KEYS_FILE = ''
    VICTORY_FSR_PATH = ''
}
foreach ($entry in $profile.GetEnumerator()) {
    [Environment]::SetEnvironmentVariable($entry.Key, [string]$entry.Value, 'Process')
}
$editable = @('VICTORY_FPS_LINE','VICTORY_PANEL','VICTORY_FULLSCREEN','VICTORY_MOUSE_CAPTURE',
    'VICTORY_IME_ENGLISH','VICTORY_DLSS_PRESET','VICTORY_AMBIENT','VICTORY_AMBIENT_SPECULAR','VICTORY_AMBIENT_AIR',
    'VICTORY_BVH_BUILDER','VICTORY_WATER_LIGHT','VICTORY_LEAVE_OUT','VICTORY_EARLY_DEPTH','VICTORY_WC_NO_BACK',
    'VICTORY_SOFT_VIEWS','VICTORY_TEXTURE_NO_WAIT','VICTORY_RELAY','VICTORY_CARD_STEPS',
    'VICTORY_INDIRECT_BATCH','VICTORY_CARD_BUFFERS_MIN_KB','VICTORY_SYNC_IN_PLACE')
foreach ($key in $editable) {
    if ($saved.ContainsKey($key)) {
        [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process')
    }
}
$env:VICTORY_MENU_FILE = $menuFile
$env:VICTORY_MENU_PLAY = $PSCommandPath
$env:VICTORY_MENU_ARGS = "-Retomar -Exe '$($title.Replace("'", "''"))'"
$env:VICTORY_MENU_CONSOLE = 'series-s'
$env:VICTORY_MENU_RES = '1440'
$env:VICTORY_MENU_FRAMEGEN = '0'
$env:VICTORY_MENU_DLSS = $Dlss
$fpsLimit = if ($PSBoundParameters.ContainsKey('Fps')) { $Fps } elseif ($saved.VICTORY_MENU_FPS -in '30','60','120','1000') {
    [int]$saved.VICTORY_MENU_FPS
} else { 1000 }
$env:VICTORY_MENU_FPS = [string]$fpsLimit
$env:VICTORY_DLSS = if ($Dlss -eq 'off') { '0' } else { '1' }
$env:VICTORY_DLSS_MODE = if ($Dlss -eq 'off') { $null } else { $Dlss }
$env:VICTORY_FRAME_INTERVAL_US = [string][int][math]::Round(1000000 / $fpsLimit)
$env:VICTORY_LOG = 'warn,victory_gpu::frame=info,victory_gpu::streamline=info'
$env:VICTORY_GAME_DIR = Split-Path -Parent $title
$env:VICTORY_HOME = $root
$build = (Get-FileHash -LiteralPath $runnerPath).Hash
$env:VICTORY_CACHE_DIR = Join-Path $root "cache/$($build.Substring(0,12))"
$env:VICTORY_DATA_DIR = Join-Path $root 'data'
$catalog = Join-Path $env:VICTORY_CACHE_DIR 'pipelines'
$book = Join-Path $catalog 'known-shaders.bin'
$cap = if ($fpsLimit -eq 1000) { 'Sem trava de 30 FPS' } else { "Limite de $fpsLimit FPS" }
Write-Host "Build $($build.Substring(0,12)) | 1920 x 1080 | DLSS $Dlss | $cap"
$prepared = Join-Path $env:VICTORY_CACHE_DIR "preparo-$Dlss.ok"
if ((Test-Path -LiteralPath $book) -and !(Test-Path -LiteralPath $prepared)) {
    Write-Host 'Preparando shaders conhecidos antes de abrir...'
    & $runnerPath translate --warm "$PSScriptRoot/shaders-observados.txt" --jobs 4 $book
    if ($LASTEXITCODE) { throw "Falha no preparo de shaders ($LASTEXITCODE)." }
    if (Test-Path -LiteralPath "$catalog/known-pipelines.bin") {
        Write-Host 'Preparando um lote de 32 pipelines conhecidas...'
        & $runnerPath warm --used --limit 32 --jobs 2
        if ($LASTEXITCODE) { throw "Falha no preparo de pipelines ($LASTEXITCODE)." }
    }
    Set-Content -LiteralPath $prepared -Value $build
}
if ($SomentePreparo) { exit 0 }
& $runnerPath run $title --console series-s --execute
exit $LASTEXITCODE
