# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.1.0] - 2026-11-17

### Added

- Heftmap: a TreeSize-style disk usage analyzer (egui) for Windows, Linux and macOS.
- App logo (a disk platter split into a colorful treemap), shown in the window and taskbar and
  embedded in the Windows `.exe` by `build.rs`.
- Parallel directory scanner (rayon) with live progress (files, folders, bytes, current path)
  and Cancel; a cancelled rescan keeps the previous results.
- Folder tree with size, **Allocated** (size on disk), a % of parent bar, recursive file and
  folder counts and the newest change below each folder. Sortable by every column, virtualized
  rows, optional hiding of files, keyboard navigation (arrows, Home/End, PageUp/PageDown).
- Side panel scoped to the selected folder:
  - Squarified, nested treemap: click selects, double-click zooms in, right-click or **⬆** zooms
    out, hovering shows path and size.
  - File types: bytes and file count per extension, case-insensitive.
  - Largest files: the top 250; clicking one reveals it in the tree.
- Disk usage is ranked by allocated size: % of parent, the default sort, treemap areas, file
  types, largest files, the side panel total and `--report` percentages. Allocated size is read
  from the directory listing itself (`FILE_FULL_DIR_INFO` on Windows, `st_blocks` on Unix), so
  scans are no slower, and online-only cloud placeholders (OneDrive, kDrive) count as 0 instead
  of appearing to fill the disk.
- Context menu: open in Explorer, Finder or the file manager (`xdg-open`), copy path, show in
  side panel.
- Toolbar with path entry, folder picker, Drives menu (drive letters on Windows, `/` and the home
  folder elsewhere) and Scan/Rescan.
- Status bar with totals (size and size on disk), scan time and the count of unreadable entries;
  unreadable folders are marked ⚠.
- **🛡 Restart as administrator** (Windows) next to the count of unreadable folders: relaunches
  through UAC and rescans the same folder. Elevated scans enable the backup privilege
  (`SeBackupPrivilege`), so folders whose ACLs exclude administrators are listed as well.
- Report mode: `heftmap --report PATH [--depth N] [--top N]` prints a size-sorted tree with
  size, size on disk and % of parent; `--help` prints usage. A bare drive such as `C:` means its
  root.
- Release builds on Windows run without a console window; report mode attaches to the calling
  console.
- Low memory use: OpenGL (glow) rendering, about 140 MB idle; fixed-size tree nodes, one shared
  name buffer and child index, and no per-file allocation in the scanner (60 MB peak for a
  460k-entry scan).
- Symlinks and junctions are not followed and hard links count once per link. On Unix, scans
  stay on the starting folder's file system.
- README with logo, badges, quick links, a platform table, a report mode example and how sizes
  are counted. The GitHub repository has a description and topics.
- MFT scan on Windows ([#1](https://github.com/PierrunoYT/heftmap/issues/1)): when run as
  administrator, folders on NTFS drives are read directly from the volume's Master File Table,
  like WizTree, instead of listing every directory. Sizes match a directory scan; the status bar
  and `--report` say *from the MFT*. Without administrator rights, or on other file systems,
  scans list folders as before.
- Windows installer: `cargo packager --release` builds a per-user NSIS setup in
  `target\installer`.

### Fixed

- MFT scan: a scan root that is not a folder falls back to listing at once instead of first
  reading the whole volume's MFT.
- MFT scan: a corrupt `$MFT` run list is reported as unreadable (and the scan falls back to
  listing folders) instead of overflowing.
- Files without a recorded modification time (no `$STANDARD_INFORMATION` in the MFT, or a zero
  timestamp from Windows) show no date instead of 1970 or 1601, and no longer replace an older
  pre-1970 date in a folder's *Last change* column.
- Selecting a file in *Largest files* or the treemap while *Show files* is off now scrolls to and
  highlights its folder in the tree table.
- A declined or failed *Restart as administrator* reports the real Windows error (such as "The
  operation was canceled by the user") instead of "os error 0".
- Linux and macOS: symlinks are skipped before their metadata is read (one system call less per
  symlink), and a corrupt block count can no longer overflow the allocated size.
- Windows: network paths (`\\server\share`) and elevated relaunch arguments containing invalid
  UTF-16 are passed on unchanged instead of being corrupted.
- `heftmap --foo` reports an unknown option instead of opening the GUI on a folder named `--foo`;
  `--version` prints the version; `heftmap --report --help` prints the help.
- Treemap labels are clipped to the visible panel as well as to their cell.
- The *Drives* menu is read each time it opens, so USB sticks and drives mapped after launch show
  up.
- *Browse…* no longer checks the typed folder on disk before opening the dialog, and *Open in file
  manager* on Linux uses the scan's file/folder flag, so an unreachable network path no longer
  freezes the window.
- Expanding a folder for the first time no longer re-sorts children the scan already sorted.
- Sorting by *Name* Z→A keeps folders above files, as A→Z does.
- *File types* and *Largest files* of a huge folder are counted a few milliseconds per frame,
  with a spinner, instead of freezing the window until done.
- `--report` piped into a command that stops reading early (such as `head`) exits instead of
  panicking.
