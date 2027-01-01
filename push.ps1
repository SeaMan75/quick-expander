param (
    [string]$Message,
    [string]$RemoteUrl,
    [string]$Tag,
    [switch]$Force
)

# 1. Инициализация Git-репозитория при первом запуске
if (-not (Test-Path ".git")) {
    Write-Host "[!] Папка .git не найдена. Инициализируем новый Git-репозиторий..." -ForegroundColor Yellow
    git init -b main
    if ($LASTEXITCODE -ne 0) {
        git init
        git branch -M main
    }
    Write-Host "[OK] Локальный репозиторий инициализирован (ветка main)." -ForegroundColor Green
}

# 2. Проверка наличия и базовых правил .gitignore для Rust и SQLite
$recommendedRules = @(
    "/target/",
    "**/*.rs.bk",
    "*.db",
    "*.db-shm",
    "*.db-wal",
    "*.sqlite",
    "*.sqlite3",
    ".env",
    "*.log"
)

if (-not (Test-Path ".gitignore")) {
    Write-Host "[!] Внимание: файл .gitignore не найден в корне репозитория!" -ForegroundColor Yellow
    $createChoice = Read-Host "Создать базовый .gitignore для Rust и SQLite? (Y/n)"
    if ($createChoice -eq "" -or $createChoice -match "^[Yy]") {
        [System.IO.File]::WriteAllLines("$PWD\.gitignore", $recommendedRules, (New-Object System.Text.UTF8Encoding($false)))
        Write-Host "[OK] Базовый .gitignore создан." -ForegroundColor Green
    }
} else {
    $gitignoreLines = Get-Content ".gitignore" | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" -and -not $_.StartsWith("#") }
    $missingRules = @()
    foreach ($rule in $recommendedRules) {
        if ($gitignoreLines -notcontains $rule) {
            $missingRules += $rule
        }
    }
    if ($missingRules.Count -gt 0) {
        Write-Host "[!] В .gitignore отсутствуют рекомендуемые исключения: $($missingRules -join ', ')" -ForegroundColor Yellow
    }
}

# 3. Проверка подключения удалённого репозитория (origin)
$existingRemote = git remote get-url origin 2>$null
if ([string]::IsNullOrWhiteSpace($existingRemote)) {
    Write-Host "`n[!] Удалённый репозиторий 'origin' ещё не настроен." -ForegroundColor Yellow
    if ([string]::IsNullOrWhiteSpace($RemoteUrl)) {
        $RemoteUrl = Read-Host "Вставьте URL репозитория на GitHub (например, https://github.com)"
    }
    if ([string]::IsNullOrWhiteSpace($RemoteUrl)) {
        Write-Host "[x] URL репозитория не указан. Создайте пустой репозиторий на GitHub и повторите запуск." -ForegroundColor Red
        exit 1
    }
    git remote add origin $RemoteUrl.Trim()
    if ($LASTEXITCODE -ne 0) {
        Write-Host "[!] Ошибка при добавлении remote origin." -ForegroundColor Red
        exit 1
    }
    Write-Host "[OK] Remote 'origin' привязан: $($RemoteUrl.Trim())" -ForegroundColor Green
}

# 4. Проверяем наличие изменений (включая новые неотслеживаемые файлы)
$status = git status --porcelain
if ([string]::IsNullOrWhiteSpace($status)) {
    Write-Host "[i] Нет изменений для коммита." -ForegroundColor Yellow
    exit 0
}

Write-Host "`n[>] Изменённые и новые файлы для индексации:" -ForegroundColor Cyan
git status -s

# 5. Проверка попадания артефактов сборки, баз данных и временных файлов в индекс
$junkPatterns = @('^target/', '/target/', '\.db$', '\.db-wal$', '\.db-shm$', '\.sqlite3?$', '\.exe$', '\.pdb$', '\.tmp$', '\.log$', '\.env$')
$suspiciousFiles = @()

foreach ($line in ($status -split "`n")) {
    if ($line.Length -lt 4) { continue }
    $filePath = $line.Substring(3).Trim().Trim('"')
    foreach ($pat in $junkPatterns) {
        if ($filePath -match $pat) {
            $suspiciousFiles += $filePath
            break
        }
    }
}

if ($suspiciousFiles.Count -gt 0 -and -not $Force) {
    Write-Host "`n[!] ВНИМАНИЕ: Обнаружены тяжёлые артефакты сборки или локальные БД, не закрытые в .gitignore:" -ForegroundColor Red
    foreach ($sf in $suspiciousFiles) {
        Write-Host "    - $sf" -ForegroundColor Yellow
    }
    $confirm = Read-Host "`nВсё равно продолжить и закоммитить эти файлы? (y/N)"
    if ($confirm -notmatch "^[Yy]") {
        Write-Host "[x] Операция отменена. Добавьте шаблоны в .gitignore и повторите." -ForegroundColor Yellow
        exit 1
    }
}

# 6. Запрос сообщения коммита, если не передано параметром
if ([string]::IsNullOrWhiteSpace($Message)) {
    $Message = Read-Host "`nВведите сообщение коммита (Enter для авто-сообщения с датой)"
    if ([string]::IsNullOrWhiteSpace($Message)) {
        $timestamp = Get-Date -Format "yyyy-MM-dd HH:mm:ss"
        $Message = "Update: $timestamp"
    }
}

# 7. Определяем имя текущей активной ветки
$branch = (git rev-parse --abbrev-ref HEAD).Trim()
if ($branch -eq "HEAD" -or [string]::IsNullOrWhiteSpace($branch)) {
    $branch = "main"
}

Write-Host "`n[>] Добавляем файлы (git add -A)..." -ForegroundColor Cyan
git add -A

Write-Host "[>] Создаём коммит: '$Message'..." -ForegroundColor Cyan
git commit -m $Message
if ($LASTEXITCODE -ne 0) {
    Write-Host "[!] Ошибка при создании коммита." -ForegroundColor Red
    exit 1
}

Write-Host "[>] Отправляем в origin/$branch..." -ForegroundColor Cyan
git push -u origin $branch
if ($LASTEXITCODE -eq 0) {
    Write-Host "[OK] Успешно отправлено на GitHub!" -ForegroundColor Green
} else {
    Write-Host "[!] Ошибка при отправке (git push). Убедитесь, что репозиторий создан на GitHub и пуст." -ForegroundColor Red
    exit 1
}

# 8. Создание и отправка тега, если передан -Tag
if (-not [string]::IsNullOrWhiteSpace($Tag)) {
    Write-Host "[>] Создаём и отправляем тег '$Tag'..." -ForegroundColor Cyan
    git tag -a $Tag -m $Tag
    git push origin $Tag
    if ($LASTEXITCODE -eq 0) {
        Write-Host "[OK] Тег $Tag отправлен!" -ForegroundColor Green
    } else {
        Write-Host "[!] Не удалось отправить тег $Tag." -ForegroundColor Red
    }
}
