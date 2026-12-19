$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$url = 'https://github.com/microsoft/terminal/releases/download/v1.25.1912.0/Microsoft.Windows.Console.ConPTY.1.25.260710002-preview.nupkg'
$checksum = '05fe9b571ea4fb198f5012405cb39a132cf23eee50feaa496524c149b2502692'
$package = Join-Path $env:OUT_DIR 'conpty.nupkg'
Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $package -TimeoutSec 120
# The runner's noninteractive Windows PowerShell session can lack Get-FileHash.
$sha256 = [Security.Cryptography.SHA256]::Create()
try {
    $digest = $sha256.ComputeHash([IO.File]::ReadAllBytes($package))
} finally {
    $sha256.Dispose()
}
if ([BitConverter]::ToString($digest).Replace('-', '') -ne $checksum) {
    throw 'Unexpected ConPTY package checksum'
}

# Expand-Archive can report success without extracting the required runtime files.
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::OpenRead($package)
try {
    $arch = $env:CONPTY_ARCH
    foreach ($path in "runtimes/win-$arch/native/conpty.dll", "build/native/runtimes/$arch/OpenConsole.exe") {
        $entry = $archive.GetEntry($path)
        if (!$entry -or !$entry.Length) {
            throw "Missing ConPTY archive entry $path"
        }
        $destination = Join-Path $env:CONPTY_DEST $entry.Name
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination, $true)
    }
} finally {
    $archive.Dispose()
}
