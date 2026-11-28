//! Release the frame callback's lock when it has no entries to visit.

use anyhow::{Context, Result, ensure};
use victory_loader::PreparedImage;

const ACQUIRE_AND_CHECK: (u32, &[u8]) = (
    0x5267738,
    &[0x48, 0x89, 0xcf, 0xe8, 0x00, 0xd4, 0xd9, 0xfa, 0x83, 0xbf, 0x2c, 0x05, 0x00, 0x00, 0x00],
);
const EMPTY_RETURN: (u32, &[u8]) = (0x5267747, &[0x0f, 0x84, 0xae, 0x05, 0x00, 0x00]);
const RELEASE_EPILOGUE: (u32, &[u8]) = (
    0x5267c7f,
    &[
        0x48, 0x89, 0xf9, 0x48, 0x81, 0xc4, 0x68, 0x04, 0x00, 0x00, 0x5b, 0x5d, 0x5f, 0x5e, 0x41,
        0x5c, 0x41, 0x5d, 0x41, 0x5e, 0x41, 0x5f, 0xc5, 0xf8, 0x77, 0xe9, 0x13, 0x5e, 0xb3, 0xff,
    ],
);
const UNLOCK: (u32, &[u8]) = (
    0x4d9dab0,
    &[
        0x48, 0x8b, 0x01, 0xff, 0x49, 0x10, 0x75, 0x2a, 0x49, 0xb8, 0x00, 0x00, 0x00, 0x00, 0xff,
        0xff, 0xff, 0xff, 0x44, 0x8d, 0x48, 0xff, 0x48,
    ],
);

pub(super) fn prepare(image: &mut PreparedImage) -> Result<()> {
    let branch = image.info.rva_to_file_offset(EMPTY_RETURN.0).context("missing empty branch")? as usize;
    for (address, expected) in [ACQUIRE_AND_CHECK, EMPTY_RETURN, RELEASE_EPILOGUE, UNLOCK] {
        let at = image.info.rva_to_file_offset(address).context("missing frame queue instruction")? as usize;
        ensure!(image.bytes.get(at..at + expected.len()) == Some(expected), "unexpected frame queue instruction at {address:#x}");
    }

    // Retain the condition and normal path. The empty branch now restores
    // the registers and releases the already-held lock via the title's epilogue.
    let displacement = RELEASE_EPILOGUE.0 as i32 - (EMPTY_RETURN.0 as i32 + EMPTY_RETURN.1.len() as i32);
    image.bytes[branch + 2..branch + 6].copy_from_slice(&displacement.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_the_empty_queue_branch_in_the_retail_image() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else { return };
        let mut image = victory_loader::prepare(&std::fs::read(path).unwrap()).unwrap();
        prepare(&mut image).unwrap();
        let branch = image.info.rva_to_file_offset(EMPTY_RETURN.0).unwrap() as usize;
        assert_eq!(&image.bytes[branch..branch + 2], &EMPTY_RETURN.1[..2]);
        let displacement = i32::from_le_bytes(image.bytes[branch + 2..branch + 6].try_into().unwrap());
        assert_eq!(EMPTY_RETURN.0.wrapping_add(6).wrapping_add_signed(displacement), RELEASE_EPILOGUE.0);
        assert!(prepare(&mut image).is_err());
    }
}
