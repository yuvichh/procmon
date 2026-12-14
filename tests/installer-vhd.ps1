# Windows integration test for starting an installer from the internal disk.
# Everything it changes is on a newly created, file-backed disk. Run in an
# elevated Windows PowerShell session, from the repository root.
$ErrorActionPreference = 'Stop'
$folder = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
$vhd = Join-Path $folder.FullName 'procmon.vhdx'
$script = Join-Path $PSScriptRoot '../src/storage/partition.ps1'
$loaderType = '{43a9ef86-0d9d-4b96-9a83-8411b8128d02}'
$mediaType = '{e0493b60-3cff-4015-a6c9-1584523e3c09}'

function Get-TestDisk {
    $d = Get-DiskImage -ImagePath $vhd | Storage\Get-Disk
    if (@($d).Count -ne 1 -or $d.IsSystem -or $d.IsBoot -or $d.BusType -ne 'File Backed Virtual') {
        throw 'The test image does not resolve to one file-backed data disk.'
    }
    $d
}
function Test-Rust($name) {
    & cargo test --locked $name -- --ignored --nocapture
    if ($LASTEXITCODE -ne 0) { throw "The Rust test $name failed." }
}
# Windows PowerShell gives a lone partition object no Count, so callers wrap
# the result in @().
function Typed($type) { Get-TestDisk | Get-Partition | Where-Object { ([string]$_.GptType).Trim('{}') -eq $type.Trim('{}') } }

try {
    $commands = Join-Path $folder.FullName 'create.txt'
    # Large enough for an install over the whole disk, which wants room for
    # a system before the installer. The file only grows with what is written.
    @("create vdisk file=`"$vhd`" maximum=65536 type=expandable", 'attach vdisk') | Set-Content -Encoding Default -LiteralPath $commands
    & "$env:SystemRoot\System32\diskpart.exe" /s $commands | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Could not create the test image' }
    Get-TestDisk | Initialize-Disk -PartitionStyle GPT
    $volumeSize = 48GB
    $volume = Get-TestDisk | New-Partition -Size $volumeSize -AssignDriveLetter
    $volume | Format-Volume -FileSystem NTFS -NewFileSystemLabel 'ProcmonFixture' -Confirm:$false | Out-Null
    $marker = "$($volume.DriveLetter):\marker.txt"
    Set-Content -LiteralPath $marker -Value 'procmon'
    $number = (Get-TestDisk).Number

    $env:PROCMON_LAB_FIXTURE = Join-Path $folder.FullName 'installer.iso'
    Test-Rust 'lab_writes_a_fixture'
    $env:PROCMON_LAB_IMAGE = $env:PROCMON_LAB_FIXTURE

    # The script on its own, into free space, with only the fixture visible.
    # A New-Partition that refuses Procmon's types sends it through DiskPart.
    function Get-Disk { Get-TestDisk }
    $env:PROCMON_OPERATION = 'list'
    $free = (& $script | ConvertFrom-Json) | Where-Object volume -eq ''
    if (!$free -or $free.max -lt 16MB) { throw 'Unallocated space missing from the targets' }
    $env:PROCMON_DISK_NUMBER = [string]$free.disk
    $env:PROCMON_DISK_GUID = $free.guid
    $env:PROCMON_PART_GUID = ''
    $env:PROCMON_ORIGINAL = [string]$free.original
    $env:PROCMON_BYTES = [string](4MB)
    $env:PROCMON_LOADER_BYTES = [string](1MB)
    $env:PROCMON_MEDIA_BYTES = [string](2MB)
    $global:ProcmonDirect = $false
    foreach ($path in 'New-Partition', 'DiskPart') {
        if ($path -eq 'DiskPart') {
            function New-Partition { throw 'Only well-known partition types.' }
        } else {
            # Note whether this Windows creates the types without DiskPart.
            function New-Partition { $input | Storage\New-Partition @args; $global:ProcmonDirect = $true }
        }
        $env:PROCMON_OPERATION = 'stage'
        $made = & $script | ConvertFrom-Json
        $loader = @(Typed $loaderType)
        $media = @(Typed $mediaType)
        if ($loader.Count -ne 1 -or $media.Count -ne 1) { throw "$path did not create both installer partitions" }
        if ($loader[0].Size -ne 1MB -or $media[0].Size -ne 2MB -or $media[0].Offset -ne $loader[0].Offset + 1MB) { throw "$path created partitions of the wrong shape" }
        if ($made.disk -ne $number -or $made.loader -ne $loader[0].Guid -or $made.media -ne $media[0].Guid) { throw "$path reported the wrong partitions" }
        if ($loader[0].DriveLetter -or $media[0].DriveLetter) { throw 'Installer partitions must stay without drive letters' }

        # Procmon's own code writes them through the raw disk and reads them back.
        $env:PROCMON_LAB_DISK = "\\.\PhysicalDrive$number"
        $env:PROCMON_LAB_SECTOR = [string]$made.sector
        Test-Rust 'lab_copies_a_real_image'

        $env:PROCMON_OPERATION = 'staged'
        $found = & $script | ConvertFrom-Json
        if ($found.count -ne 2 -or $found.bytes -ne 3MB -or $found.disk -ne $number) { throw 'Installer not reported after staging' }
        $env:PROCMON_OPERATION = 'unstage'
        & $script
        if (@(Typed $loaderType).Count + @(Typed $mediaType).Count -ne 0) { throw 'Installer partitions were not removed' }
        "Staged and removed an installer through $path."
    }
    "New-Partition accepted Procmon's partition types: $global:ProcmonDirect"
    Remove-Item function:\New-Partition
    Remove-Item function:\Get-Disk
    Remove-Item Env:\PROCMON_LAB_DISK

    # The app's whole path: shrink the volume, copy, boot entry, removal.
    $env:PROCMON_LAB_DISK_NUMBER = [string]$number
    Test-Rust 'lab_stages_and_removes_an_installer'
    Test-Rust 'firmware_keeps_and_forgets_the_boot_entry'

    # An install over the whole disk, up to the restart that would erase it:
    # the installer at the end of what the volume gave up, with Procmon's
    # boot-time program, its list of partitions and the installer's answers.
    Test-Rust 'lab_stages_a_whole_disk_install'

    # The volume that was shrunk still holds its files and checks clean.
    if ((Get-Content -LiteralPath $marker) -ne 'procmon') { throw 'The shrunk volume lost a file' }
    $scan = Repair-Volume -DriveLetter $volume.DriveLetter -Scan
    if ($scan -ne 'NoErrorsFound') { throw "The shrunk volume reports: $scan" }
    $after = Get-TestDisk | Get-Partition | Where-Object Guid -eq $volume.Guid
    if ($after.Size -ge $volumeSize) { throw 'The volume was not shrunk' }
    'Installer workflow tests passed.'
} finally {
    if (Test-Path $vhd) {
        $attachment = Get-DiskImage -ImagePath $vhd
        if ($attachment.Attached) { Dismount-DiskImage -ImagePath $vhd | Out-Null }
    }
    Remove-Item -LiteralPath $folder.FullName -Recurse -Force
}
