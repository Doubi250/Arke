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
    public static string Test(string account,string path,string pipe,string[] privateFiles) {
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
                        foreach(string secret in privateFiles) {
                            try { using(var f=File.Open(secret,FileMode.Open,FileAccess.Read,FileShare.ReadWrite|FileShare.Delete)) {ans+="P";} }
                            catch(UnauthorizedAccessException) {}
                        }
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
    $null=Invoke-AccessAdp client lab-check
    $privateFiles=@("$env:ADP_HOME\metadata\pool.db","$env:ADP_HOME\test.dpapi")
    $cache=@(Get-ChildItem -LiteralPath (Join-Path $status.settings.cache 'clean') -File)
    if (!$cache) {throw 'No local sample to check'}
    $privateFiles+=$cache[0].FullName
    foreach ($secret in $privateFiles) {if (!(Test-Path -LiteralPath $secret -PathType Leaf)) {throw 'Missing private file'}}
    foreach ($mode in 'disk','network') {
        $paths=@($file)
        if ($mode -eq 'network') {
            $unc='\\ADP\'+$status.pool.Substring(0,8)+'\'+(Split-Path -Leaf $file)
            $paths+=$unc
        }
        foreach ($expected in '','R','RW','') {
            $grants=@()
            if ($expected) { $grants+=@{sid=$sid;write=($expected -eq 'RW')} }
            $null=Invoke-AccessAdp call settings.apply (@{patch=@{access=$grants;mount_type=$mode}}|ConvertTo-Json -Depth 5 -Compress)
            foreach ($path in $paths) {
                if ([IO.File]::ReadAllText($path) -cne 'owner') {throw 'Owner cannot access volume'}
                $got=[AdpAccessCheck]::Test($sid,$path,$pipe,$privateFiles)
                $channel=if ($path -eq $file) {$mode} else {'UNC'}
                Write-Host "$channel effective flags [$got] expected [$expected]"
                if ($got -cne $expected) { throw 'Volume, direct storage or management permissions mismatch' }
            }
        }
    }
} finally {
    $null=Invoke-AccessAdp call settings.apply (@{patch=@{access=@();mount_type=$status.settings.mount_type}}|ConvertTo-Json -Depth 5 -Compress)
    [IO.File]::Delete($file)
}
