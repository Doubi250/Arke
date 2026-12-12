$ErrorActionPreference = 'Stop'
if (Test-Path "${env:ProgramFiles(x86)}\WinFsp\inc\winfsp\winfsp.h") {return}
$msi = Join-Path $env:TEMP 'adp-winfsp-2.2.26323.msi'
Invoke-WebRequest 'https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi' -OutFile $msi
if ((Get-FileHash $msi).Hash -ne '36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19') {throw 'WinFsp checksum mismatch'}
$msiexec = Start-Process msiexec.exe -ArgumentList "/i ""$msi"" /qn /norestart ADDLOCAL=ALL" -Wait -WindowStyle Hidden -PassThru
if ($msiexec.ExitCode -ne 0) {throw "WinFsp setup exit $($msiexec.ExitCode)"}
