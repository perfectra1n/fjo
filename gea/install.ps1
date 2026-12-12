<#
.SYNOPSIS
    gea has moved to its own repository: https://github.com/perfectra1n/gea

.DESCRIPTION
    irm https://raw.githubusercontent.com/perfectra1n/gea/main/install.ps1 | iex

    This file is what is left at the address gea's installer had while gea was
    developed in the fjo repository. It installs nothing itself: it downloads the
    installer from gea's repository and runs it, so the old command keeps working.

    $env:GEA_VERSION and $env:GEA_INSTALL_DIR are read by that installer. It runs in
    this process, so it sees them as they are.
#>

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Url = 'https://raw.githubusercontent.com/perfectra1n/gea/main/install.ps1'

Write-Host 'gea: gea has moved to https://github.com/perfectra1n/gea; running its installer'

# To a file first: a download that fails must be an error here, and must not reach the
# interpreter as an empty script that "succeeds".
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("gea-install-" + [Guid]::NewGuid().ToString('N') + '.ps1')
try {
    try {
        Invoke-WebRequest -Uri $Url -OutFile $tmp -UseBasicParsing
    } catch {
        throw "gea: could not download ${Url}: $($_.Exception.Message)"
    }
    $installer = if (Test-Path -LiteralPath $tmp) { Get-Content -LiteralPath $tmp -Raw } else { $null }
    if ([string]::IsNullOrWhiteSpace($installer)) {
        throw "gea: downloaded an empty installer from $Url"
    }
    # Run the text, not the file. `irm | iex` works under the default execution policy,
    # which refuses to run a downloaded .ps1 file; this has to work wherever that did.
    & ([scriptblock]::Create($installer))
} finally {
    Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
}
