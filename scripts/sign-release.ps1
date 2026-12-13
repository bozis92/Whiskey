#requires -Version 7.4
# Publisher tool. The private key stays outside the repository and release.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Assets,
      [string]$KeyFile = "$env:LOCALAPPDATA\Whiskey\Publisher\Whiskey-01.dpapi")
$ErrorActionPreference='Stop'
$repo = Split-Path $PSScriptRoot
$version = (Get-Content "$repo/launcher/src-tauri/tauri.conf.json" -Raw | ConvertFrom-Json).version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected a stable x.y.z version' }
$assetsPath = (Resolve-Path -LiteralPath $Assets).ProviderPath
$names = 'whiskey-win64.zip','whiskey-source.zip'
$lines = foreach ($name in $names) {
    $digest = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $assetsPath $name)).Hash.ToLowerInvariant()
    "$digest  $name"
}
$manifest = "# Whiskey nerofrizzy/Whiskey v$version" + [char]10 + ($lines -join [char]10) + [char]10
$bytes = [Text.Encoding]::UTF8.GetBytes($manifest)
$rsa = [Security.Cryptography.RSA]::Create()
try {
    $der = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($KeyFile), $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
    $read = 0
    $rsa.ImportPkcs8PrivateKey($der, [ref]$read)
    if ($read -ne $der.Length -or [Convert]::ToHexString($rsa.ExportRSAPublicKey()) -cne [Convert]::ToHexString([IO.File]::ReadAllBytes("$repo/launcher/src-tauri/update-public.der"))) {
        throw 'Incorrect publisher key'
    }
    $sig = $rsa.SignData($bytes,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)
    $text = $manifest + '# RSA-SHA256 ' + [Convert]::ToHexString($sig) + [char]10
    [IO.File]::WriteAllText((Join-Path $assetsPath 'SHA256SUMS.txt'),$text,[Text.UTF8Encoding]::new($false))
} finally {
    if ($der) { [Array]::Clear($der,0,$der.Length) }
    $rsa.Dispose()
}
