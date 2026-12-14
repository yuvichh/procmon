# Exercise the bundled script with an in-memory disk layout on any PowerShell
# host. Every Storage cmdlet it calls is shadowed in this scope.
$ErrorActionPreference = 'Stop'
$script = Join-Path $PSScriptRoot '../src/storage/partition.ps1'
$disk = [pscustomobject]@{
    Guid='a235382b-e412-4f99-a50e-f95e028d13ab'; Number=2; FriendlyName='Test SSD';
    IsOffline=$false; IsReadOnly=$false; IsClustered=$false; HealthStatus='Healthy';
    PartitionStyle='GPT'; LargestFreeExtent=128MB; AllocatedSize=256MB; Size=1GB; LogicalSectorSize=512
    BusType='NVMe'
}
$part = [pscustomobject]@{
    Guid='8d739023-1dba-4702-a985-07e5eaa04500'; DriveLetter='C'; Offset=1MB; Size=256MB;
    GptType='{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}'; IsSystem=$false; IsBoot=$true
}
$writes = [System.Collections.Generic.List[string]]::new()
$parts = [System.Collections.Generic.List[object]]::new()
$parts.Add($part)
$failType = ''
function Get-Disk { $disk }
function Get-PhysicalDisk { @{ BusType='NVMe' }; @{ BusType='SATA' } }
function Get-Partition { process { $parts.ToArray() } }
function Update-HostStorageCache {}
function Get-Volume { process { @{ FileSystem='NTFS'; HealthStatus='Healthy' } } }
function Get-PartitionSupportedSize { process { @{ SizeMin=128MB } } }
function New-Partition {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$InputObject,[uint64]$Size,[uint64]$Offset,[string]$GptType)
    process {
        if ($InputObject.Guid -ne $disk.Guid) {throw 'Wrong disk'}
        if ($GptType) {
            if ($GptType -eq $failType) {throw 'Simulated failure'}
            foreach ($other in $parts) {
                if ($Offset -lt $other.Offset + $other.Size -and $other.Offset -lt $Offset + $Size) {throw 'Overlaps a partition'}
            }
            $new = [pscustomobject]@{
                Guid="{$([guid]::NewGuid())}"; DriveLetter=$null; Offset=$Offset; Size=$Size; GptType=$GptType
                IsSystem=$false; IsBoot=$false; DiskNumber=$disk.Number; PartitionNumber=$parts.Count + 1
            }
            $parts.Add($new)
            $writes.Add("typed $Offset $Size")
            return $new
        }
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
function Remove-Partition {
    [CmdletBinding(SupportsShouldProcess)]param([Parameter(ValueFromPipeline)]$InputObject)
    process {
        [void]$parts.Remove($InputObject)
        $writes.Add("remove $($InputObject.Offset)")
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
# What an install over the whole disk goes by: where each place ends, how the
# disk is connected, how many NVMe drives there are, and the volumes on it.
if ($rows[0].end -ne 1023MB -or $rows[1].end -ne 257MB) { throw "Incorrect ends: $($rows[0].end) $($rows[1].end)" }
foreach ($row in $rows) {
    if ($row.bus -ne 'NVMe' -or $row.nvme -ne 1 -or $row.sector -ne 512 -or $row.letters -ne 'C') { throw 'Incorrect disk facts' }
}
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

# Staging an installer: shrink, then a loader and an installer partition at
# the start of the freed space.
$loaderType = '{43a9ef86-0d9d-4b96-9a83-8411b8128d02}'
$mediaType = '{e0493b60-3cff-4015-a6c9-1584523e3c09}'
function Staged { $env:PROCMON_OPERATION='staged'; $found = & $script | ConvertFrom-Json; $env:PROCMON_OPERATION='stage'; $found }
if ((Staged).count -ne 0) {throw 'Expected no installer yet'}
$writes.Clear()
$env:PROCMON_ORIGINAL=[string]$part.Size
$env:PROCMON_LOADER_BYTES=[string](4MB)
$env:PROCMON_MEDIA_BYTES=[string](32MB)
$env:PROCMON_BYTES=[string](36MB)
MustReject # no room left for aligning the partitions
$env:PROCMON_LOADER_BYTES=[string](4MB + 1)
$env:PROCMON_BYTES=[string](64MB)
MustReject
$env:PROCMON_LOADER_BYTES=[string](4MB)
$made = & $script | ConvertFrom-Json
$expected = @("shrink $(160MB)", "typed $(161MB) $(4MB)", "typed $(165MB) $(32MB)")
if (Compare-Object $writes $expected -SyncWindow 0) {throw "Unexpected staging: $writes"}
$loader = $parts | Where-Object GptType -eq $loaderType
$media = $parts | Where-Object GptType -eq $mediaType
if ($made.disk -ne 2 -or $made.sector -ne 512 -or $made.loader -ne $loader.Guid -or $made.media -ne $media.Guid) {throw 'Staging reported the wrong partitions'}
$found = Staged
if ($found.count -ne 2 -or $found.bytes -ne 36MB -or $found.disk -ne 2 -or $found.sector -ne 512) {throw 'Installer not found after staging'}
$env:PROCMON_ORIGINAL=[string]$part.Size
MustReject # one installer at a time
$env:PROCMON_OPERATION='unstage'
& $script | Out-Null
if ($parts.Count -ne 1 -or (Staged).count -ne 0) {throw 'Installer partitions were not removed'}

# Into existing free space: the largest gap wins, and nothing shrinks.
$parts.Add([pscustomobject]@{ Guid='{5b1f7f6b-4a1c-4d0e-9d57-1c5a9a1f2e30}'; DriveLetter=$null; Offset=400MB; Size=100MB; GptType='{0fc63daf-8483-4772-8e79-3d69d8477de4}'; IsSystem=$false; IsBoot=$false })
$writes.Clear()
$env:PROCMON_PART_GUID=''
$env:PROCMON_ORIGINAL=[string]$disk.AllocatedSize
$env:PROCMON_BYTES=[string](64MB)
& $script | Out-Null
$expected = @("typed $(500MB) $(4MB)", "typed $(504MB) $(32MB)")
if (Compare-Object $writes $expected -SyncWindow 0) {throw "Unexpected staging in free space: $writes"}
$env:PROCMON_OPERATION='unstage'
& $script | Out-Null
# For an install over the whole disk the installer goes at the end of that
# gap, so that all the room before it is one piece.
$writes.Clear()
$env:PROCMON_OPERATION='stage'
$env:PROCMON_PLACE='end'
& $script | Out-Null
$expected = @("typed $(987MB) $(4MB)", "typed $(991MB) $(32MB)")
if (Compare-Object $writes $expected -SyncWindow 0) {throw "Unexpected staging at the end of free space: $writes"}
$env:PROCMON_PLACE=''
$env:PROCMON_OPERATION='unstage'
& $script | Out-Null
$env:PROCMON_OPERATION='stage'
$env:PROCMON_MEDIA_BYTES=[string](600MB)
MustReject # no gap that large

# A failure after the loader partition exists removes it again. DiskPart is
# the fallback for creating partitions; keep it out of reach here.
$env:PROCMON_MEDIA_BYTES=[string](32MB)
$systemRoot = $env:SystemRoot
$env:SystemRoot = Join-Path ([IO.Path]::GetTempPath()) 'procmon-no-such-windows'
$failType = $mediaType
$writes.Clear()
$failed = $false
try { & $script | Out-Null } catch { $failed = $true } finally { $env:SystemRoot = $systemRoot }
$expected = @("typed $(500MB) $(4MB)", "remove $(500MB)")
if (!$failed -or $parts.Count -ne 2 -or (Compare-Object $writes $expected -SyncWindow 0)) {throw "Expected the loader partition to be rolled back: $writes"}
'Partition workflow tests passed.'
