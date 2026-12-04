use std::ffi::{c_void, OsStr};
use std::io::{self, Write};
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{self, null_mut};
use std::slice;

use rand::RngCore;
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DeleteFileW, FlushFileBuffers, GetDiskFreeSpaceW, GetFileSizeEx,
    SetFilePointerEx, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_BEGIN,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

// FSCTL_GET_RETRIEVAL_POINTERS control code for NTFS retrieval pointers.
const FSCTL_GET_RETRIEVAL_POINTERS: u32 = 0x90073;

// Output buffer for retrieval pointers. 64 KiB holds ~4095 extents per call,
// enough for all but extremely fragmented files; the loop paginates anyway.
const OUT_BUF: usize = 64 * 1024;
const CHUNK: usize = 1 << 20; // 1 MiB write chunks

#[repr(C)]
struct Extent {
    next_vcn: i64,
    lcn: i64,
}

#[repr(C)]
struct RetrievalPointersBuffer {
    extent_count: u32,
    _unused: u32,
    starting_vcn: i64,
    extents: [Extent; 1],
}

#[repr(C)]
struct StartingVcnInputBuffer {
    starting_vcn: i64,
}

/// Owns a Win32 HANDLE and closes it on drop.
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn to_wide(path: &str) -> Vec<u16> {
    OsStr::new(path).encode_wide().chain(Some(0)).collect()
}

/// Extract the volume root ("C:\") from a path like "C:\Users\...\file.txt".
fn volume_root(path: &str) -> String {
    if let Some(pos) = path.find(':') {
        let rest = &path[pos + 1..];
        if rest.starts_with('\\') {
            // include the backslash: "C:\"
            return path[..=pos + 1].to_string();
        }
        return format!("{}\\", &path[..=pos]);
    }
    "\\\\?\\".to_string()
}

fn win32(ok: i32, what: &str) -> io::Result<()> {
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).map_err(|e| {
            io::Error::new(e.kind(), format!("{what}: {e}"))
        })
    }
}

/// Query every NTFS data run (extent) of the open file.
fn retrieve_extents(handle: HANDLE) -> io::Result<Vec<(i64, i64, u64)>> {
    let mut extents: Vec<(i64, i64, u64)> = Vec::new();
    let mut start_vcn: i64 = 0;
    let mut first = true;

    loop {
        let input = StartingVcnInputBuffer { starting_vcn: start_vcn };
        let mut out = [0u8; OUT_BUF];
        let mut returned: u32 = 0;

        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_RETRIEVAL_POINTERS,
                &input as *const _ as *const c_void,
                mem::size_of::<StartingVcnInputBuffer>() as u32,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                &mut returned,
                null_mut(), // synchronous (no OVERLAPPED)
            )
        };

        if ok == 0 {
            if first {
                return Ok(Vec::new());
            }
            // STATUS_END_OF_FILE / no more extents: done.
            break;
        }
        first = false;

        if (returned as usize) < mem::size_of::<RetrievalPointersBuffer>() {
            break;
        }

        let hdr: &RetrievalPointersBuffer =
            unsafe { &*(out.as_ptr() as *const RetrievalPointersBuffer) };

        let total = hdr.extent_count as usize;
        if total == 0 {
            break;
        }

        // Cap the count to what actually fits in the returned buffer so we
        // never read past it; the loop continues from the last next_vcn read.
        let capacity = (out.len() - mem::size_of::<RetrievalPointersBuffer>())
            / mem::size_of::<Extent>();
        let count = total.min(capacity);

        let mut prev_vcn = hdr.starting_vcn;
        let exts = unsafe { slice::from_raw_parts(hdr.extents.as_ptr(), count) };
        for e in exts {
            let clusters = (e.next_vcn - prev_vcn) as u64;
            extents.push((prev_vcn, e.lcn, clusters));
            prev_vcn = e.next_vcn;
        }

        start_vcn = prev_vcn;

        if count < total {
            // Buffer filled; continue pagination from where we left off.
            continue;
        }
        break;
    }

    Ok(extents)
}

/// Overwrite `[offset, offset + len)` of the open file with random data.
fn overwrite_range(handle: HANDLE, offset: u64, len: u64) -> io::Result<()> {
    let mut new_pos: i64 = 0;
    win32(
        unsafe { SetFilePointerEx(handle, offset as i64, &mut new_pos, FILE_BEGIN) },
        "SetFilePointerEx",
    )?;

    let mut buf = vec![0u8; CHUNK];
    let mut rng = rand::thread_rng();
    let mut remaining = len;

    while remaining > 0 {
        let step = remaining.min(CHUNK as u64) as usize;
        rng.fill_bytes(&mut buf[..step]);

        let mut written: u32 = 0;
        win32(
            unsafe {
                WriteFile(
                    handle,
                    buf.as_ptr() as *const u8,
                    step as u32,
                    &mut written,
                    null_mut(), // synchronous
                )
            },
            "WriteFile",
        )?;
        if written as u64 != step as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short write while shredding",
            ));
        }
        remaining -= written as u64;
    }

    Ok(())
}

fn run(path: &str, yes: bool) -> io::Result<()> {
    let wide = to_wide(path);

    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(), // lpSecurityAttributes
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error()).map_err(|e| {
            io::Error::new(e.kind(), format!("open \"{path}\": {e}"))
        });
    }
    let _guard = HandleGuard(handle);

    // File size.
    let mut size: i64 = 0;
    win32(unsafe { GetFileSizeEx(handle, &mut size) }, "GetFileSizeEx")?;
    if size < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative file size",
        ));
    }

    // Volume cluster size (needed to convert VCN <-> byte offset).
    let root = volume_root(path);
    let root_wide = to_wide(&root);
    let mut sectors_per_cluster: u32 = 0;
    let mut bytes_per_sector: u32 = 0;
    let mut _free: u32 = 0;
    let mut _total: u32 = 0;
    win32(
        unsafe {
            GetDiskFreeSpaceW(
                root_wide.as_ptr(),
                &mut sectors_per_cluster,
                &mut bytes_per_sector,
                &mut _free,
                &mut _total,
            )
        },
        "GetDiskFreeSpaceW",
    )?;
    let cluster_size = (sectors_per_cluster as u64) * (bytes_per_sector as u64);

    println!("E-Shredder");
    println!("  target : {path}");
    println!("  size   : {} bytes ({:.2} MiB)", size, size as f64 / (1024.0 * 1024.0));
    println!("  cluster: {cluster_size} bytes");

    // Data runs.
    let extents = retrieve_extents(handle)?;
    println!("  data runs (VCN -> LCN, clusters):");
    if extents.is_empty() {
        println!("    <none: file is resident/small or empty>");
    } else {
        for (i, (vcn, lcn, clusters)) in extents.iter().enumerate() {
            let tag = if *lcn == -1 {
                "  [HOLE / SPARSE / UNALLOCATED — skip]"
            } else {
                ""
            };
            println!("    [{i}] VCN {vcn} -> LCN {lcn}  ({clusters} clusters){tag}");
        }
    }

    // Explicit verification 
    if !yes {
        print!("\nVerify the runs above with DiskEditor, then type YES to shred: ");
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        if line.trim() != "YES" {
            println!("Aborted — nothing was changed.");
            return Ok(());
        }
    }

    println!("\nShredding ...");

    let size_u = size as u64;

    if size_u == 0 {
        println!("  empty file: nothing to overwrite");
    } else if extents.is_empty() {
        // Resident file (data lives in the MFT record): overwrite the whole
        // stream directly.
        overwrite_range(handle, 0, size_u)?;
        println!("  overwrote resident stream ({size_u} bytes)");
    } else {
        for (vcn, lcn, clusters) in &extents {
            if *lcn == -1 {
                continue; // no allocated clusters to touch
            }
            let offset = (*vcn as u64) * cluster_size;
            let mut len = (*clusters as u64) * cluster_size;
            if offset >= size_u {
                continue;
            }
            let max = size_u.saturating_sub(offset);
            if len > max {
                len = max; // do not extend the file past EOF
            }
            if len == 0 {
                continue;
            }
            overwrite_range(handle, offset, len)?;
            println!("  overwrote VCN {vcn} -> LCN {lcn} ({len} bytes)");
        }
    }

    win32(unsafe { FlushFileBuffers(handle) }, "FlushFileBuffers")?;
    println!("  flushed to disk");

    // Release the file handle, then remove the directory entry. Clusters are
    // already overwritten, so deletion completes the secure erase.
    drop(_guard);
    let wide_del = to_wide(path);
    win32(unsafe { DeleteFileW(wide_del.as_ptr()) }, "DeleteFileW")?;

    println!("Securely erased and deleted: {path}");
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.len() < 2 {
        eprintln!("Usage: e-shredder.exe <FILE_PATH> [--yes]");
        eprintln!();
        eprintln!("Securely erase a file from NTFS by overwriting its data runs.");
        eprintln!("Without --yes you must type YES after reviewing the data runs.");
        std::process::exit(2);
    }

    let mut path: Option<String> = None;
    let mut yes = false;
    for a in args.iter().skip(1) {
        if a == "--yes" {
            yes = true;
        } else if path.is_none() {
            path = Some(a.clone());
        }
    }
    let path = match path {
        Some(p) => p,
        None => {
            eprintln!("Usage: e-shredder.exe <FILE_PATH> [--yes]");
            std::process::exit(2);
        }
    };

    if let Err(e) = run(&path, yes) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
