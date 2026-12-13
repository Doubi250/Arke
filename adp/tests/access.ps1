# Verify Windows' effective access checks with a restricted copy of our own token.
# The extra SID is the sole restricting SID. Both the ordinary and the restricting
# DACL pass must succeed. No secondary local account/password is created.
#requires -Version 7.4
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin)
$ErrorActionPreference='Stop'
$cli=Join-Path $Bin adp.exe
function Invoke-AccessAdp {
    $r=& $cli --json @args
    if ($LASTEXITCODE) { throw 'Lab request failed' }
    $r | ConvertFrom-Json -NoEnumerate
}
$status=Invoke-AccessAdp status
if (!$status.demo -or !$status.mounted -or !$status.service -or $status.settings.access.Count) {throw 'Use a clean, mounted lab service'}
if (!('AdpAccessCheck' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Principal;
using Microsoft.Win32.SafeHandles;
public static class AdpAccessCheck {
    [StructLayout(LayoutKind.Sequential)]
    struct Group {public IntPtr Sid;public uint Attributes;}
    [DllImport("advapi32.dll",SetLastError=true)]
    static extern bool CreateRestrictedToken(SafeAccessTokenHandle original,uint flags,uint denyCount,IntPtr deny,uint privilegeCount,IntPtr privileges,uint restrictCount,ref Group group,out SafeAccessTokenHandle reduced);
    public static string Test(string account,string path,string pipe) {
        var sid=new SecurityIdentifier(account);
        var data=new byte[sid.BinaryLength];
        sid.GetBinaryForm(data,0);
        var pin=GCHandle.Alloc(data,GCHandleType.Pinned);
        try {
            using (var id=WindowsIdentity.GetCurrent()) {
                var group=new Group{Sid=pin.AddrOfPinnedObject()};
                SafeAccessTokenHandle token;
                if(!CreateRestrictedToken(id.AccessToken,1,0,IntPtr.Zero,0,IntPtr.Zero,1,ref group,out token)) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
                using (token) {
                    return WindowsIdentity.RunImpersonated(token,()=>{
                        string ans="";
                        try { if(File.ReadAllText(path)=="owner")ans+="R"; } catch(UnauthorizedAccessException) {}
                        try { using(var writer=File.Open(path,FileMode.Open,FileAccess.Write)) {ans+="W";} } catch(UnauthorizedAccessException) {}
                        try { using(var manager=File.Open(pipe,FileMode.Open,FileAccess.ReadWrite)){ans+="M";} } catch(UnauthorizedAccessException) {}
                        return ans;
                    });
                }
            }
        } finally { pin.Free(); }
    }
}
'@
}
$file=Join-Path $status.volume ('acl-'+[guid]::NewGuid()+'.txt')
$sid='S-1-5-21-1234567890-1234567890-1234567890-1234'
$pipe=(Get-Content -Raw -LiteralPath "$env:ADP_HOME\runtime.json" | ConvertFrom-Json).pipe
[IO.File]::WriteAllText($file,'owner')
$null=Invoke-AccessAdp sync $file
try {
    foreach ($expected in '','R','RW','') {
        $grants=@()
        if ($expected) { $grants+=@{sid=$sid;write=($expected -eq 'RW')} }
        $null=Invoke-AccessAdp call settings.apply (@{patch=@{access=$grants}}|ConvertTo-Json -Depth 5 -Compress)
        $got=[AdpAccessCheck]::Test($sid,$file,$pipe)
        Write-Host "effective flags [$got] expected [$expected]"
        if ($got -cne $expected) { throw 'Volume or management permissions mismatch' }
    }
} finally {
    $null=Invoke-AccessAdp call settings.apply '{"patch":{"access":[]}}'
    [IO.File]::Delete($file)
}
