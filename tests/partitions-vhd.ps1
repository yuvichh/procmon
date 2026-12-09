# Windows integration test. Only a newly created, file-backed test disk is visible
# to the workflow. Run in an elevated Windows PowerShell session.
$ErrorActionPreference = 'Stop'
$folder = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
$image = Join-Path $folder.FullName 'procmon.vhdx'
$script = Join-Path $PSScriptRoot '../src/storage/partition.ps1'

function Get-TestDisk {
    $d = Get-DiskImage -ImagePath $image | Storage\Get-Disk
    if (@($d).Count -ne 1 -or $d.IsSystem -or $d.IsBoot -or $d.BusType -ne 'File Backed Virtual') {
        throw 'The test image does not resolve to one file-backed data disk.'
    }
    $d
}

try {
    $commands = Join-Path $folder.FullName 'create.txt'
    # DiskPart reads scripts in the Windows ANSI code page. A UTF-16 BOM
    # makes the first command unrecognizable and DiskPart prints its help.
    @("create vdisk file=`"$image`" maximum=512 type=expandable", 'attach vdisk') | Set-Content -Encoding Default -LiteralPath $commands
    & "$env:SystemRoot\System32\diskpart.exe" /s $commands | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Could not create the test image' }
    $d = Get-TestDisk
    if ($d.PartitionStyle -ne 'RAW') { throw 'Expected a new blank disk' }
    $d | Initialize-Disk -PartitionStyle GPT
    $volume = Get-TestDisk | New-Partition -Size 384MB -AssignDriveLetter
    $volume | Format-Volume -FileSystem NTFS -NewFileSystemLabel 'ProcmonFixture' -Confirm:$false | Out-Null

    # Keep the real Storage provider but restrict enumeration to the fixture.
    function Get-Disk { Get-TestDisk }
    $env:PROCMON_OPERATION = 'list'
    $rows = & $script | ConvertFrom-Json
    $source = $rows | Where-Object volume -eq $volume.DriveLetter
    if (!$source -or $source.max -lt 16MB) { throw 'NTFS test volume missing from shrink targets' }
    $env:PROCMON_DISK_NUMBER = [string]$source.disk
    $env:PROCMON_DISK_GUID = $source.guid
    $env:PROCMON_PART_GUID = $source.partition
    $env:PROCMON_VOLUME = $source.volume
    $env:PROCMON_OFFSET = [string]$source.offset
    $env:PROCMON_ORIGINAL = [string]$source.original
    $env:PROCMON_BYTES = [string](16MB)
    $env:PROCMON_OPERATION = 'shrink'
    & $script
    $after = Get-TestDisk | Get-Partition | Where-Object Guid -eq $source.partition
    if ($after.Size -ne ($source.original - 16MB)) { throw 'Unexpected size after shrink' }

    $env:PROCMON_OPERATION = 'list'
    $space = (& $script | ConvertFrom-Json) | Where-Object volume -eq ''
    if (!$space -or $space.max -lt 16MB) { throw 'Unallocated space missing' }
    $env:PROCMON_ORIGINAL = [string]$space.original
    $env:PROCMON_OPERATION = 'create'
    & $script
    $created = @(Get-TestDisk | Get-Partition | Where-Object { $_.Size -eq 16MB -and $_.Type -eq 'Basic' })
    if ($created.Count -ne 1) { throw 'Expected one new 16 MiB data partition' }
} finally {
    if (Test-Path $image) {
        $attachment = Get-DiskImage -ImagePath $image
        if ($attachment.Attached) { Dismount-DiskImage -ImagePath $image | Out-Null }
    }
    Remove-Item -LiteralPath $folder.FullName -Recurse -Force
}
