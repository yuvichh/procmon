# The Rust page supplies a typed size and the identity from the reviewed plan.
# All geometry is re-read in this process before issuing one storage operation.
function EligibleDisk($d) {
    $d.PartitionStyle -eq 'GPT' -and $d.Guid -and !$d.IsOffline -and !$d.IsReadOnly -and !$d.IsClustered -and $d.HealthStatus -eq 'Healthy'
}
function Shrinkable($p) {
    ([string]$p.GptType).Trim('{}') -eq 'ebd0a0a2-b9e5-4433-87c0-68b6b72699c7' -and $p.Guid -and
        $p.DriveLetter -and !$p.IsSystem -and !$p.IsHidden -and !$p.IsReadOnly -and !$p.IsOffline
}
function Options($d) {
    if ($d.LargestFreeExtent -ge 1MB) {
        [pscustomobject]@{ disk=$d.Number; guid=[string]$d.Guid; name=[string]$d.FriendlyName; volume=''; partition=''; offset=0; original=[uint64]$d.AllocatedSize; max=[uint64]$d.LargestFreeExtent }
    }
    foreach ($p in @($d | Get-Partition -ErrorAction SilentlyContinue)) {
        if (!(Shrinkable $p)) { continue }
        $v = $p | Get-Volume -ErrorAction SilentlyContinue
        if ($v.FileSystem -ne 'NTFS' -or $v.HealthStatus -ne 'Healthy') { continue }
        $limits = $p | Get-PartitionSupportedSize -ErrorAction SilentlyContinue
        if (!$limits -or !$limits.SizeMin -or $limits.SizeMin -ge $p.Size) { continue }
        $space = $p.Size - $limits.SizeMin
        if ($space -ge 1MB) {
            [pscustomobject]@{ disk=$d.Number; guid=[string]$d.Guid; name=[string]$d.FriendlyName; volume=[string]$p.DriveLetter; partition=[string]$p.Guid; offset=$p.Offset; original=$p.Size; max=$space }
        }
    }
}
if ($env:PROCMON_OPERATION -eq 'list') {
    $rows = @(foreach ($d in @(Get-Disk)) { if (EligibleDisk $d) { Options $d } })
    ConvertTo-Json -InputObject $rows -Compress
} else {
    # Serialize writes from multiple Procmon windows and reject a stale plan
    # after acquiring the lock. The kernel validates geometry at the write.
    $guid = [guid]$env:PROCMON_DISK_GUID
    $lock = [Threading.Mutex]::new($false, "Global\Procmon.Partitions.$guid")
    $acquired = $false
    try {
        try { $acquired = $lock.WaitOne(0) } catch [Threading.AbandonedMutexException] { $acquired = $true }
        if (!$acquired) { throw 'Another partition operation is in progress on this disk.' }
        $matchesByGuid = @(Get-Disk | Where-Object { [string]$_.Guid -eq $env:PROCMON_DISK_GUID })
        if ($matchesByGuid.Count -ne 1) { throw 'Disk identity changed. Refresh the list.' }
        $d = $matchesByGuid[0]
        if (!(EligibleDisk $d) -or $d.Number -ne [uint32]$env:PROCMON_DISK_NUMBER) { throw 'Disk changed. Refresh the list.' }
        $bytes = [uint64]$env:PROCMON_BYTES
        if ($bytes -lt 1MB -or ($bytes % 1MB) -ne 0) { throw 'Enter a whole number of MiB.' }
        if ($env:PROCMON_OPERATION -eq 'create') {
            if ($d.AllocatedSize -ne [uint64]$env:PROCMON_ORIGINAL -or $bytes -gt $d.LargestFreeExtent) { throw 'The disk layout changed. Refresh the list and review the available space.' }
            $new = $d | New-Partition -Size $bytes
            "Created unformatted partition $($new.PartitionNumber) on disk $($d.Number)."
        } elseif ($env:PROCMON_OPERATION -eq 'shrink') {
            $p = @($d | Get-Partition | Where-Object { [string]$_.Guid -eq $env:PROCMON_PART_GUID })
            if ($p.Count -ne 1) { throw 'Partition identity changed. Refresh the list.' }
            $p = $p[0]
            if (!(Shrinkable $p) -or $p.Offset -ne [uint64]$env:PROCMON_OFFSET -or $p.Size -ne [uint64]$env:PROCMON_ORIGINAL -or [string]$p.DriveLetter -ne $env:PROCMON_VOLUME) { throw 'Partition changed. Review the new layout.' }
            $v = $p | Get-Volume
            $min = ($p | Get-PartitionSupportedSize).SizeMin
            if ($v.FileSystem -ne 'NTFS' -or $v.HealthStatus -ne 'Healthy' -or !$min -or $bytes -ge $p.Size -or ($p.Size - $bytes) -lt $min) { throw 'Windows cannot shrink this volume by that amount.' }
            $p | Resize-Partition -Size ($p.Size - $bytes) -Confirm:$false
            "Shrank $($p.DriveLetter): by $($bytes / 1MB) MiB. The space is unallocated and ready for the installer."
        } else { throw 'Unknown partition operation.' }
    } finally {
        if ($acquired) { $lock.ReleaseMutex() }
        $lock.Dispose()
    }
}
