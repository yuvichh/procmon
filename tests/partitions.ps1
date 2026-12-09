# Exercise the bundled script with an in-memory disk layout on any PowerShell
# host. Every Storage cmdlet it calls is shadowed in this scope.
$ErrorActionPreference = 'Stop'
$script = Join-Path $PSScriptRoot '../src/storage/partition.ps1'
$disk = [pscustomobject]@{
    Guid='a235382b-e412-4f99-a50e-f95e028d13ab'; Number=2; FriendlyName='Test SSD';
    IsOffline=$false; IsReadOnly=$false; IsClustered=$false; HealthStatus='Healthy';
    PartitionStyle='GPT'; LargestFreeExtent=128MB; AllocatedSize=256MB
}
$part = [pscustomobject]@{
    Guid='8d739023-1dba-4702-a985-07e5eaa04500'; DriveLetter='C'; Offset=1MB; Size=256MB;
    GptType='{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}'; IsSystem=$false; IsBoot=$true
}
$writes = [System.Collections.Generic.List[string]]::new()
function Get-Disk { $disk }
function Get-Partition { process { $part } }
function Get-Volume { process { @{ FileSystem='NTFS'; HealthStatus='Healthy' } } }
function Get-PartitionSupportedSize { process { @{ SizeMin=128MB } } }
function New-Partition {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$InputObject,[uint64]$Size)
    process {
        if ($InputObject.Guid -ne $disk.Guid) {throw 'Wrong disk'}
        $writes.Add("create $Size")
        $disk.AllocatedSize += $Size
        @{ PartitionNumber=3 }
    }
}
function Resize-Partition {
    [CmdletBinding(SupportsShouldProcess)]param([Parameter(ValueFromPipeline)]$InputObject,[uint64]$Size)
    process {
        if ($InputObject.Guid -ne $part.Guid) {throw 'Wrong partition'}
        $writes.Add("shrink $Size")
        $part.Size = $Size
    }
}
function MustReject {
    $before = $writes.Count
    $failed = $false
    try { & $script | Out-Null } catch { $failed=$true }
    if (!$failed -or $writes.Count -ne $before) { throw 'Expected plan rejection before any write' }
}
$env:PROCMON_OPERATION='list'
$rows = & $script | ConvertFrom-Json
if ($rows.Count -ne 2 -or $writes.Count -ne 0 -or $rows[1].max -ne 128MB) { throw 'Incorrect read-only layout' }
$env:PROCMON_DISK_GUID=$disk.Guid
$env:PROCMON_DISK_NUMBER='2'
$env:PROCMON_ORIGINAL=[string]$disk.AllocatedSize
$env:PROCMON_BYTES=[string](16MB)
$env:PROCMON_OPERATION='create'
& $script | Out-Null
if ($writes[0] -ne "create $(16MB)") {throw 'Expected one unformatted partition'}
MustReject # same request after disk layout changed
$env:PROCMON_OPERATION='shrink'
$env:PROCMON_PART_GUID=$part.Guid
$env:PROCMON_VOLUME='C'
$env:PROCMON_OFFSET=[string]$part.Offset
$env:PROCMON_ORIGINAL=[string]$part.Size
$disk.IsOffline=$true
MustReject
$disk.IsOffline=$false
$part.IsSystem=$true
MustReject
$part.IsSystem=$false
$env:PROCMON_BYTES=[string](129MB)
MustReject
$env:PROCMON_BYTES=[string](32MB)
$env:PROCMON_DISK_NUMBER='3'
MustReject
$env:PROCMON_DISK_NUMBER='2'
& $script | Out-Null
if ($writes.Count -ne 2 -or $writes[1] -ne "shrink $(224MB)") {throw 'Incorrect shrink size'}
MustReject
'Partition workflow tests passed.'
