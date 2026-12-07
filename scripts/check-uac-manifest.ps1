[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Exe,
    [string]$Expected = 'requireAdministrator'
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Exe)) {
    throw "Exe introuvable: $Exe"
}

$Exe = (Resolve-Path -LiteralPath $Exe).Path

# mt.exe est fourni par le SDK Windows, pas toujours présent dans le PATH.
$roots = @(
    "${env:ProgramFiles(x86)}\Windows Kits\10\bin",
    "${env:ProgramFiles}\Windows Kits\10\bin"
)

$mt = $roots |
    Where-Object { Test-Path -LiteralPath $_ } |
    ForEach-Object { Get-ChildItem -Path (Join-Path $_ '*\x64\mt.exe') -ErrorAction SilentlyContinue } |
    Sort-Object FullName -Descending |
    Select-Object -First 1

if (-not $mt) {
    $command = Get-Command mt.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($command) {
        $mt = Get-Item -LiteralPath $command.Source
    }
}

if (-not $mt) {
    throw "mt.exe introuvable dans le SDK Windows (Windows Kits\10\bin\*\x64) ni dans le PATH."
}

$manifest = Join-Path ([System.IO.Path]::GetTempPath()) ("duallink-manifest-" + [Guid]::NewGuid().ToString('N') + ".xml")

try {
    # La ressource RT_MANIFEST porte l'identifiant 1.
    & $mt.FullName -nologo "-inputresource:$Exe;#1" "-out:$manifest"
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $manifest)) {
        throw "mt.exe n'a pas extrait le manifeste de $Exe (code $LASTEXITCODE)."
    }

    [xml]$xml = Get-Content -LiteralPath $manifest -Raw
    $node = $xml.SelectSingleNode("//*[local-name()='requestedExecutionLevel']")
    $level = if ($node) { $node.GetAttribute('level') } else { $null }

    if ($level -ne $Expected) {
        throw "Niveau UAC '$level' dans $Exe (attendu '$Expected')."
    }

    Write-Host "UAC OK: $Exe -> $level"
}
finally {
    Remove-Item -LiteralPath $manifest -Force -ErrorAction SilentlyContinue
}
