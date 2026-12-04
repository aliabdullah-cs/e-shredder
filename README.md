# e-shredder

Securely erase a file from an NTFS volume by overwriting its allocated data runs, then deleting it.

## What it does

`e-shredder` is a Windows-native Rust CLI tool that securely deletes files on NTFS by:

1. Opening the target file for read/write.
2. Querying the file's NTFS data runs (VCN → LCN extent mappings) via `FSCTL_GET_RETRIEVAL_POINTERS`.
3. Overwriting every allocated extent with cryptographically random bytes.
4. Flushing to disk and deleting the directory entry.

This overwrites the actual disk clusters the file occupies, making recovery of the original contents far harder than a plain `delete`.

## Requirements

- **OS:** Windows (the tool uses Win32/Native NTFS APIs).
- **File system:** NTFS volumes only.
- **Build:** Rust toolchain (`cargo`/`rustc`).

## Build

```bash
cargo build --release
```

The binary is produced at `target/release/e-shredder.exe`.

## Usage

```powershell
e-shredder.exe <FILE_PATH> [--yes]
```

### Arguments

| Argument | Meaning |
|----------|---------|
| `<FILE_PATH>` | Path to the file to securely erase (required). |
| `--yes` | Skip the interactive confirmation. Required for scripting/automation. |

### Examples

Shred a file interactively (you must type `YES` to confirm):

```powershell
.\target\release\e-shredder.exe C:\Users\You\Documents\secret.txt
```

Shred without prompting (useful in scripts):

```powershell
.\target\release\e-shredder.exe C:\Users\You\Documents\secret.txt --yes
```

Exit codes:

- `0` — success (or user-aborted confirmation)
- `1` — runtime error (e.g. file not found)
- `2` — usage error (missing arguments)

## How it works

1. `CreateFileW` opens the target with `GENERIC_READ | GENERIC_WRITE`.
2. `GetFileSizeEx` reads the file size; `GetDiskFreeSpaceW` reads the volume cluster size.
3. `DeviceIoControl` with `FSCTL_GET_RETRIEVAL_POINTERS` (control code `0x90073`) enumerates the file's allocated NTFS extents (VCN → LCN mappings), paginating the 64 KiB output buffer for fragmented files.
4. Each allocated extent is overwritten with random bytes from `rand::thread_rng()` in 1 MiB chunks. The final extent is clamped so it never extends the file past EOF.
5. `FlushFileBuffers` forces the writes to disk.
6. The handle is closed (RAII `HandleGuard`) and `DeleteFileW` removes the directory entry.

Resident/small files (data stored directly in the MFT record, no external extents) are detected and their entire stream is overwritten directly.

## ⚠️ Important caveats

This tool overwrites **logical clusters**, which works well on traditional HDDs but has limits on other media:

- **SSDs / NVMe:** Wear leveling and over-provisioning mean overwriting a logical cluster may not erase the physical flash cells. Original data may remain in spare areas. Use the drive manufacturer's secure-erase command for SSDs instead.
- **NTFS compressed or encrypted files:** Writing may allocate new clusters rather than overwrite in place, leaving original data in old clusters.
- **Alternate data streams:** Only the main `$DATA` stream is shredded; named ADS are not touched.
- **Sparse files:** Unallocated (hole) clusters are skipped — there is nothing allocated to overwrite.
- **Metadata:** Filenames, timestamps, and MFT records may linger until reused by the filesystem.

For maximum assurance on SSDs or highly sensitive data, combine this with full-disk encryption (BitLocker) and the drive's native secure-erase feature.

## License

MIT — see `LICENSE` if you add one.
