# The Rust page supplies a typed size and the identity from the reviewed plan.
# All geometry is re-read in this process before issuing one storage operation.
$MiB = [uint64]1MB
# Partition types only Procmon uses: the installer's UEFI loader and the
# installer itself. Windows gives such partitions no volume or drive letter.
$LoaderType = '43a9ef86-0d9d-4b96-9a83-8411b8128d02'
$MediaType = 'e0493b60-3cff-4015-a6c9-1584523e3c09'
function EligibleDisk($d) {
    $d.PartitionStyle -eq 'GPT' -and $d.Guid -and !$d.IsOffline -and !$d.IsReadOnly -and !$d.IsClustered -and $d.HealthStatus -eq 'Healthy'
}
function Shrinkable($p) {
    ([string]$p.GptType).Trim('{}') -eq 'ebd0a0a2-b9e5-4433-87c0-68b6b72699c7' -and $p.Guid -and
        $p.DriveLetter -and !$p.IsSystem -and !$p.IsHidden -and !$p.IsReadOnly -and !$p.IsOffline
}
# What an install over the whole disk has to know about it: how it is
# connected, how many NVMe drives Windows sees, and which volumes would go.
function Facts($d, $nvme) {
    $letters = @($d | Get-Partition -ErrorAction SilentlyContinue | Where-Object DriveLetter | ForEach-Object { [string]$_.DriveLetter }) -join ''
    @{ bus=[string]$d.BusType; sector=[uint32]$d.LogicalSectorSize; nvme=[uint32]$nvme; letters=$letters }
}
function Options($d, $nvme) {
    $facts = Facts $d $nvme
    if ($d.LargestFreeExtent -ge 1MB) {
        # Where that space ends, or 0 when it is too small to say.
        $gap = @([uint64]0, [uint64]0)
        try { $gap = FreeGap $d $MiB } catch {}
        [pscustomobject](@{ disk=$d.Number; guid=[string]$d.Guid; name=[string]$d.FriendlyName; volume=''; partition=''; offset=0; original=[uint64]$d.AllocatedSize; max=[uint64]$d.LargestFreeExtent; end=[uint64]($gap[0] + $gap[1]) } + $facts)
    }
    foreach ($p in @($d | Get-Partition -ErrorAction SilentlyContinue)) {
        if (!(Shrinkable $p)) { continue }
        $v = $p | Get-Volume -ErrorAction SilentlyContinue
        if ($v.FileSystem -ne 'NTFS' -or $v.HealthStatus -ne 'Healthy') { continue }
        $limits = $p | Get-PartitionSupportedSize -ErrorAction SilentlyContinue
        if (!$limits -or !$limits.SizeMin -or $limits.SizeMin -ge $p.Size) { continue }
        $space = $p.Size - $limits.SizeMin
        if ($space -ge 1MB) {
            [pscustomobject](@{ disk=$d.Number; guid=[string]$d.Guid; name=[string]$d.FriendlyName; volume=[string]$p.DriveLetter; partition=[string]$p.Guid; offset=$p.Offset; original=$p.Size; max=$space; end=[uint64]($p.Offset + $p.Size) } + $facts)
        }
    }
}
# The installer partitions on every disk.
function Staged {
    @(foreach ($d in @(Get-Disk)) {
        $d | Get-Partition -ErrorAction SilentlyContinue | Where-Object { ([string]$_.GptType).Trim('{}') -in $LoaderType, $MediaType }
    })
}
# The partition named by the plan, checked again against what was reviewed.
function ShrinkTarget($d, [uint64]$bytes) {
    $p = @($d | Get-Partition | Where-Object { [string]$_.Guid -eq $env:PROCMON_PART_GUID })
    if ($p.Count -ne 1) { throw 'Partition identity changed. Refresh the list.' }
    $p = $p[0]
    if (!(Shrinkable $p) -or $p.Offset -ne [uint64]$env:PROCMON_OFFSET -or $p.Size -ne [uint64]$env:PROCMON_ORIGINAL -or [string]$p.DriveLetter -ne $env:PROCMON_VOLUME) { throw 'Partition changed. Review the new layout.' }
    $v = $p | Get-Volume
    $min = ($p | Get-PartitionSupportedSize).SizeMin
    if ($v.FileSystem -ne 'NTFS' -or $v.HealthStatus -ne 'Healthy' -or !$min -or $bytes -ge $p.Size -or ($p.Size - $bytes) -lt $min) { throw 'Windows cannot shrink this volume by that amount.' }
    $p
}
function AlignUp([uint64]$n) { [uint64]($n + ($MiB - $n % $MiB) % $MiB) }
# Start and length of the largest gap between partitions that holds $need
# bytes.
function FreeGap($d, [uint64]$need) {
    $best = $null
    $bestLength = [uint64]0
    $cursor = $MiB
    $limit = [uint64]$d.Size - $MiB
    $spans = @(@($d | Get-Partition | Sort-Object Offset) | ForEach-Object { ,@([uint64]$_.Offset, [uint64]($_.Offset + $_.Size)) })
    $spans += ,@($limit, $limit)
    foreach ($span in $spans) {
        $from = AlignUp $cursor
        if ($span[0] -gt $from) {
            $length = [uint64]($span[0] - $from)
            $length = [uint64]($length - $length % $MiB)
            if ($length -ge $need -and $length -gt $bestLength) { $best = $from; $bestLength = $length }
        }
        if ($span[1] -gt $cursor) { $cursor = $span[1] }
    }
    if ($null -eq $best) { throw 'There is not enough unallocated space in one piece for the installer.' }
    ,@([uint64]$best, [uint64]$bestLength)
}
# A partition of one of Procmon's types. DiskPart accepts any type; some
# Windows versions only take the well-known ones through New-Partition.
function NewTyped($d, [uint64]$offset, [uint64]$size, $type) {
    # Only a partition that was not there before may be taken for the new
    # one, or removed again.
    $before = @($d | Get-Partition | ForEach-Object { [string]$_.Guid })
    try {
        $made = $d | New-Partition -Offset $offset -Size $size -GptType "{$type}"
    } catch {
        $commands = [IO.Path]::GetTempFileName()
        try {
            @("select disk $($d.Number)", "create partition primary size=$([uint64]($size / $MiB)) offset=$([uint64]($offset / 1KB)) id=$type") | Set-Content -Encoding Default -LiteralPath $commands
            & "$env:SystemRoot\System32\diskpart.exe" /s $commands | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'Windows could not create the installer partition.' }
        } finally { Remove-Item -LiteralPath $commands -ErrorAction SilentlyContinue }
        Update-HostStorageCache
        $made = @($d | Get-Partition | Where-Object { $_.Offset -eq $offset -and $before -notcontains [string]$_.Guid })
        if ($made.Count -ne 1) { throw 'Windows could not create the installer partition.' }
        $made = $made[0]
    }
    if ($made.Offset -ne $offset -or $made.Size -ne $size -or ([string]$made.GptType).Trim('{}') -ne $type -or !$made.Guid) {
        if ($before -notcontains [string]$made.Guid) { $made | Remove-Partition -Confirm:$false -ErrorAction SilentlyContinue }
        throw 'Windows created a different partition than planned. It was removed.'
    }
    $made
}
if ($env:PROCMON_OPERATION -eq 'list') {
    $nvme = 0
    if (Get-Command Get-PhysicalDisk -ErrorAction SilentlyContinue) { $nvme = @(Get-PhysicalDisk | Where-Object { [string]$_.BusType -eq 'NVMe' }).Count }
    $rows = @(foreach ($d in @(Get-Disk)) { if (EligibleDisk $d) { Options $d $nvme } })
    ConvertTo-Json -InputObject $rows -Compress
} elseif ($env:PROCMON_OPERATION -eq 'staged') {
    $found = @(Staged)
    $bytes = [uint64]0
    foreach ($p in $found) { $bytes += [uint64]$p.Size }
    $number = 0
    $sector = 512
    $loader = @($found | Where-Object { ([string]$_.GptType).Trim('{}') -eq $LoaderType })
    if ($loader.Count) {
        $number = $loader[0].DiskNumber
        $sector = @(Get-Disk | Where-Object { $_.Number -eq $number })[0].LogicalSectorSize
    }
    ConvertTo-Json -Compress @{ count=$found.Count; bytes=$bytes; disk=[uint32]$number; sector=[uint32]$sector }
} elseif ($env:PROCMON_OPERATION -eq 'unstage') {
    $found = @(Staged)
    foreach ($p in $found) { $p | Remove-Partition -Confirm:$false }
    if ($found.Count) { 'Removed the installer. The space it used is unallocated.' } else { 'There was no installer to remove.' }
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
            $p = ShrinkTarget $d $bytes
            $p | Resize-Partition -Size ($p.Size - $bytes) -Confirm:$false
            "Shrank $($p.DriveLetter): by $($bytes / 1MB) MiB. The space is unallocated and ready for the installer."
        } elseif ($env:PROCMON_OPERATION -eq 'stage') {
            # Make room if asked, then put the loader and installer partitions
            # at the start of the free space, next to the volume they came
            # from. For an install over the whole disk they go at its end,
            # so that everything before them is one piece for the new system.
            $loader = [uint64]$env:PROCMON_LOADER_BYTES
            $media = [uint64]$env:PROCMON_MEDIA_BYTES
            if ($loader -lt $MiB -or $media -lt $MiB -or ($loader % $MiB) -ne 0 -or ($media % $MiB) -ne 0) { throw 'Unexpected installer size.' }
            if (@(Staged).Count) { throw 'An installer is already on a disk. Remove it first.' }
            $need = [uint64]($loader + $media)
            if ($env:PROCMON_PART_GUID) {
                if ($bytes -lt $need + $MiB) { throw 'The space to free is smaller than the installer.' }
                $p = ShrinkTarget $d $bytes
                $p | Resize-Partition -Size ($p.Size - $bytes) -Confirm:$false
                $now = @($d | Get-Partition | Where-Object { [string]$_.Guid -eq $env:PROCMON_PART_GUID })[0]
                $start = AlignUp ([uint64]($now.Offset + $now.Size))
            } else {
                if ($d.AllocatedSize -ne [uint64]$env:PROCMON_ORIGINAL) { throw 'The disk layout changed. Refresh the list and review the available space.' }
                $gap = FreeGap $d $need
                $start = $gap[0]
                if ($env:PROCMON_PLACE -eq 'end') { $start = [uint64]($gap[0] + $gap[1] - $need) }
            }
            $made = @()
            try {
                $made += NewTyped $d $start $loader $LoaderType
                $made += NewTyped $d ([uint64]($start + $loader)) $media $MediaType
            } catch {
                foreach ($m in $made) { $m | Remove-Partition -Confirm:$false -ErrorAction SilentlyContinue }
                throw
            }
            ConvertTo-Json -Compress @{ disk=$d.Number; sector=[uint32]$d.LogicalSectorSize; loader=[string]$made[0].Guid; media=[string]$made[1].Guid }
        } else { throw 'Unknown partition operation.' }
    } finally {
        if ($acquired) { $lock.ReleaseMutex() }
        $lock.Dispose()
    }
}
