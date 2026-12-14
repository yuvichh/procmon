# Procmon

A small system monitor for your computer.

<p align="center"><img src="docs/image.png" alt="Procmon"></p>

## What it shows

- **Overview:** everything below, on one screen.
- **Memory:** how much RAM is in use, and which apps are using it. Apps that sit idle while holding a lot of memory are marked, with a button to quit them.
- **Activity:** CPU use, and any process that is stuck, spinning, or eating the CPU, with a button to fix it.
- **Process details:** click any process to quit, force quit or pause it, and to see every thread. Blocked threads come first. Read stacks shows what each thread is waiting on.
- **Graphics:** how busy the GPU is, and which apps are using it. A short benchmark measures the GPU in real units, trillions of operations per second and gigabytes per second. Run it for a minute to see whether the GPU slows down as it heats up.
- **Storage:** what is filling your disk, shown as boxes you can click into. Review old caches, logs and temporary files here. On Windows, Storage can also make room for a second operating system and start its installer from an `.iso`, with no USB drive. It can replace Windows with Omarchy the same way.
- **Recovery:** brings back deleted photos, videos, music and documents from memory cards, USB drives and external disks. Files deleted from FAT and exFAT drives come back with their names and folders. Procmon also searches the whole disk for files by their contents, so it finds them even after a card was formatted. You can preview each file before saving it to another disk. Nothing on the disk being recovered is changed.
- **Devices:** connected hardware, and whether its drivers are running.

## Install

Download it from [proc.yuvich.com](https://proc.yuvich.com).

- **macOS 15 or later:** open the `.dmg` and drag Procmon into Applications.
- **Linux:** unpack the `.tar.xz` and run `./install.sh`, or install the `.deb`.
- **Windows:** unzip it and run `procmon.exe`.

## Build

The macOS app is in `macos/` and needs Xcode 26. The Linux and Windows app is the Rust code in the main folder. If you use [Nix](https://nixos.org), run `nix develop` first to get the exact Rust tools.

```sh
make run       # start a debug build
make test      # run the tests
make install   # macOS: build Procmon.app and copy it to /Applications
make dmg       # macOS: build a .dmg in dist/
make linux     # Linux: build a .tar.xz in dist/
```

## Good to know

- Some processes belong to the system. Additional details may require root on Linux or an Administrator session on Windows.
- macOS guards folders like Desktop, Documents and Downloads one by one. Procmon asks once for Full Disk Access instead. If you say no, those folders are left out of scans, and macOS never asks again.
- macOS does not let one app stop another app's threads. To free a stuck thread, quit or force quit its process.
- Recovery reads disks block by block, so it needs an administrator's permission. macOS and Linux ask for a password (on Linux through UDisks2, or run Procmon with `sudo`). On Windows, click **Restart as Administrator** on the Recovery page. Recovery opens the source disk read-only.
- Recover files as soon as you can, and don't save anything new to that disk until then. New files can take the space deleted ones used.
- Files deleted from a Mac's built-in SSD rarely come back: the SSD erases freed space within minutes, and its contents are encrypted. Look in Time Machine or iCloud instead.

## Platform support

| Feature | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Overview, process lists, sustained CPU and high-memory alerts | Swift app | Rust app | Rust app |
| Memory | Kernel pressure, wired and compressed memory | Estimated pressure, anonymous pages, cache, slab and buffers | Estimated pressure, commit, cache and kernel pools |
| Thread inspection and process control | Mach thread states and sampled stacks | Scheduler states, kernel stacks or wait channels | Scheduler states and user stacks with Windows Debugging Tools |
| Per-process traffic | `nettop` | Established TCP sockets visible to `ss` (iproute2) | Established TCP sockets with extended statistics, enabled when running as Administrator |
| Power | Battery details, per-process energy and sleep assertions | Battery supply and systemd inhibitors | Battery/AC status and Windows power requests |
| Devices and drivers | Hardware, kernel and system extensions | sysfs devices and loaded kernel modules | Present Plug and Play devices and running system drivers |
| GPU load and benchmark | Metal | Vulkan | Direct3D 11 |
| Storage | Treemap, cleanup and Trash | Treemap, per-user cleanup, desktop Trash and removing the installer Procmon left behind | Treemap, per-user cleanup, Recycle Bin, partition preparation, starting an installer from an ISO and installing Omarchy over the whole disk |
| Recovery | FAT/exFAT names, signatures and native previews | Same recovery engine features with Linux disk access | Same recovery engine features with Windows disk access |

On Linux and Windows, the memory pressure estimate uses available physical RAM. It becomes elevated below 15% and critical below 5%. The Memory page lists high-memory processes that averaged under 3% of a core for a minute. Inspect a process before deciding whether to quit it.

Linux stack visibility depends on kernel permissions. Windows can ask an application window to close, pause or resume a process, or force it to end. Reading user stacks and file handles uses the x64 console debugger (`cdb.exe`) from Debugging Tools for Windows. TCP and UDP endpoints can be inspected independently of that debugger.

Recovery includes built-in previews for common images and embedded JPEGs from supported camera raw files. For additional previews on Linux and Windows, Procmon can use FFmpeg for video frames and HEIC/AVIF, FFplay for audio and video playback, and Poppler’s `pdftoppm` for PDFs. These tools read a pipe from the recovery source. Codec support and streaming layout determine which files can be previewed. Elevated sessions use system-installed decoders.

## Install Linux beside Windows without a USB drive

1. Download the installer `.iso` of the Linux distribution you want.
2. Open **Storage → Install from an ISO without a USB drive → Open Storage as Administrator**, then **Choose ISO…**.
3. Enter how much space the new system should get, and choose **Shrink and add installer** on the drive to take it from. Procmon shrinks that drive, copies the installer into two small partitions beside it and leaves the rest unallocated. If the disk already has unallocated space, choose **Add installer here** instead.
4. Choose **Restart into the installer**. In the installer, install into the unallocated space on that disk. Do not pick an option that erases the whole disk: that removes Windows.
5. Back in Windows, **Remove installer…** deletes the two partitions and the boot entry.

Back up important files and keep your BitLocker recovery key at hand before you start. This needs a computer that starts through UEFI and a healthy GPT disk. Procmon shows the exact disk and sizes for you to confirm, and checks the copy by reading it back.

The installer starts once, on the next restart. If Windows starts instead, choose **Procmon installer** in your computer's boot menu, or in Windows under **Settings → System → Recovery → Advanced startup → Use a device**.

Ubuntu, Fedora, Arch and Alpine images start this way. Debian's standard installer only looks for its files on CD and USB drives, so it stops soon after it starts. Windows installer images are not supported.

## Replace Windows with Omarchy without a USB drive

This erases a whole disk: Windows, your files and every other partition on it. Back up what you need first.

1. Download the Omarchy 4.6.1 `.iso` and turn Secure Boot off in your computer's firmware settings.
2. Open **Storage → Install from an ISO without a USB drive → Open Storage as Administrator**, then **Choose ISO…**.
3. Choose **Erase disk and install…**. Procmon checks the download, shrinks a drive by about 6 GB and copies the installer there. Nothing is erased yet.
4. Choose **Restart and erase…**. The computer restarts and asks one last time. Press **Y** to erase the disk. Any other key starts Windows again.
5. Omarchy installs itself in a few minutes and restarts. On its first start you choose your language, name and password. The password also unlocks the disk.
6. In Omarchy, install Procmon and open **Storage → Installer left on the disk → Remove installer…**. That deletes the installer and gives its space to Omarchy. `sudo procmon --remove-installer` does the same in a terminal.

It works when the disk is the computer's only NVMe drive, the computer starts through UEFI and Secure Boot is off. Other kinds of drive may be connected. Procmon tells you before it changes anything if your computer does not fit.

Only Omarchy 4.6.1 is supported. Procmon answers the installer's questions for it, and those answers were tried with this release only.

This is new. It was tested from start to finish in an emulator, not yet on many real computers. If the install stops part way, restart: the installer starts again.

Storage can also only make room: **Prepare space for dual boot** shrinks an NTFS drive and leaves the space unallocated, or creates an unformatted partition in space that is already free. For MBR disks, formatting and drive letters, it opens Windows Disk Management. [Microsoft’s Disk Management guide](https://support.microsoft.com/en-us/windows/experience/storage-filemanagement/disk-management-in-windows)
