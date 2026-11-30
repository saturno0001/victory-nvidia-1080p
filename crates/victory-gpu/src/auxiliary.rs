//! Bytecode of the runtime's own D3DCompiler shaders. The title translator
//! has a different cache and unchanged keys.

use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use victory_pipeline::{Cache, CacheKey};
use windows::Win32::Graphics::Direct3D::{Fxc::D3DCompile, ID3DBlob};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
use windows::core::{PCSTR, w};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static COMPILED: AtomicU64 = AtomicU64::new(0);
static SAVE_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Where to keep the runtime's own shader bytecode.
pub fn use_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(error) => tracing::warn!(%error, "no auxiliary shader cache"),
    }
}

fn compiler() -> Option<blake3::Hash> {
    static HASH: OnceLock<Option<blake3::Hash>> = OnceLock::new();
    *HASH.get_or_init(|| {
        // SAFETY: querying the loaded compiler and writing into our path buffer.
        let mut path = vec![0u16; 32_768];
        let len = unsafe {
            let module = GetModuleHandleW(w!("d3dcompiler_47.dll").as_ptr());
            if module.is_null() {
                return None;
            }
            GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize
        };
        if len == 0 || len >= path.len() {
            return None;
        }
        let path = std::ffi::OsString::from_wide(&path[..len]);
        Some(blake3::hash(&std::fs::read(path).ok()?))
    })
}

fn cache_key(compiler: blake3::Hash, name: PCSTR, entry: PCSTR, target: PCSTR, source: &str) -> CacheKey {
    let mut hash = blake3::Hasher::new();
    hash.update(compiler.as_bytes());
    for field in [name, entry, target] {
        // SAFETY: all three arguments are live, nul-terminated compiler names.
        hash.update(unsafe { field.as_bytes() });
        hash.update(b"\0");
    }
    hash.update(source.as_bytes());
    CacheKey::versioned("runtime.d3dcompiler-47", 1, hash.finalize().as_bytes())
}

fn checked(mut packed: Vec<u8>) -> Option<Vec<u8>> {
    let (checksum, code) = packed.split_at_checked(32)?;
    if !code.starts_with(b"DXBC") || blake3::hash(code).as_bytes() != checksum {
        return None;
    }
    packed.drain(..32);
    Some(packed)
}

/// Compiles built-in HLSL as before, using validated bytecode from the SSD
/// when it matches the source, compiler, and entry.
pub(crate) fn compile(
    source: &str,
    name: PCSTR,
    entry: PCSTR,
    target: PCSTR,
) -> windows::core::Result<Vec<u8>> {
    let cached = CACHE.get().and_then(|cache| {
        compiler().map(|compiler| (cache, cache_key(compiler, name, entry, target, source)))
    });
    if let Some((cache, key)) = &cached
        && let Ok(bytes) = std::fs::read(cache.path_for(key))
        && let Some(code) = checked(bytes)
    {
        HITS.fetch_add(1, Relaxed);
        return Ok(code);
    }
    let code = compile_source(source, name, entry, target)?;
    COMPILED.fetch_add(1, Relaxed);
    if let Some((cache, key)) = cached {
        let mut packed = Vec::with_capacity(32 + code.len());
        packed.extend_from_slice(blake3::hash(&code).as_bytes());
        packed.extend_from_slice(&code);
        if let Err(error) = cache.publish(&key, &packed) {
            SAVE_FAILURES.fetch_add(1, Relaxed);
            tracing::warn!(%error, "could not save an auxiliary shader");
        }
    }
    Ok(code)
}

fn compile_source(source: &str, name: PCSTR, entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: source and names live through the call; output locations are ours.
    let compiled = unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), name, None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(error) = compiled {
        if let Some(errors) = &errors {
            tracing::warn!("a shader of ours: {}", String::from_utf8_lossy(blob_bytes(errors)));
        }
        return Err(error);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    Ok(blob_bytes(&code).to_vec())
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the bytes belong to the live blob.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

/// Prepares the bytecode and creates the bootstrap pipelines on the driver,
/// without loading a title or starting a window.
pub fn prepare() -> anyhow::Result<(u64, u64)> {
    anyhow::ensure!(CACHE.get().is_some(), "auxiliary shader cache is unavailable");
    anyhow::ensure!(compiler().is_some(), "the installed D3D compiler could not be identified");
    let host = crate::host::host().ok_or_else(|| anyhow::anyhow!("no D3D12 device for auxiliary shaders"))?;
    let (hits, compiled, save_failures) = (
        HITS.load(Relaxed),
        COMPILED.load(Relaxed),
        SAVE_FAILURES.load(Relaxed),
    );
    host.prepare_auxiliary()?;
    crate::indirect::prepare_auxiliary(&host.device)?;
    crate::ambient::prepare_auxiliary()?;
    crate::compose::Composer::new(host, DXGI_FORMAT_R8G8B8A8_UNORM)?;
    anyhow::ensure!(SAVE_FAILURES.load(Relaxed) == save_failures, "could not save all auxiliary shader bytecode");
    Ok((COMPILED.load(Relaxed) - compiled, HITS.load(Relaxed) - hits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::s;

    #[test]
    fn accepts_only_intact_bytecode() {
        let code = b"DXBCsample";
        let mut packed = blake3::hash(code).as_bytes().to_vec();
        packed.extend_from_slice(code);
        assert_eq!(checked(packed.clone()).as_deref(), Some(code.as_slice()));
        assert!(checked(packed[..31].to_vec()).is_none());
        packed[33] ^= 1;
        assert!(checked(packed).is_none());
    }

    #[test]
    fn identifies_source_entry_target_and_compiler() {
        let key = |dll: &[u8], name, entry, target, source| cache_key(blake3::hash(dll), name, entry, target, source);
        let base = key(b"dll", s!("clamp"), s!("main"), s!("cs_5_1"), "A");
        assert_ne!(base, key(b"updated", s!("clamp"), s!("main"), s!("cs_5_1"), "A"));
        assert_ne!(base, key(b"dll", s!("other"), s!("main"), s!("cs_5_1"), "A"));
        assert_ne!(base, key(b"dll", s!("clamp"), s!("other"), s!("cs_5_1"), "A"));
        assert_ne!(base, key(b"dll", s!("clamp"), s!("main"), s!("ps_5_1"), "A"));
        assert_ne!(base, key(b"dll", s!("clamp"), s!("main"), s!("cs_5_1"), "B"));
    }
}
