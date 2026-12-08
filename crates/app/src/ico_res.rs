//! Pure-Rust `.ico` to Win32 32-bit `.res` resource compiler for `RT_ICON` (`3`) and
//! `RT_GROUP_ICON` (`14`). Avoids any external `winres` crate or `rc.exe` SDK dependency while
//! producing byte-exact 4-byte-aligned PE icon resources accepted by MSVC `link.exe` / `cvtres.exe`.

#![allow(dead_code)]

const ICONDIR_LEN: usize = 6;
const ICONDIRENTRY_LEN: usize = 16;
const RES_NULL_HEADER: [u8; 32] = [
    0, 0, 0, 0, // DataSize = 0
    32, 0, 0, 0, // HeaderSize = 32
    0xFF, 0xFF, 0x00, 0x00, // TYPE = 0xFFFF, 0x0000
    0xFF, 0xFF, 0x00, 0x00, // NAME = 0xFFFF, 0x0000
    0, 0, 0, 0, // DataVersion = 0
    0, 0, // MemoryFlags = 0
    0, 0, // LanguageId = 0
    0, 0, 0, 0, // Version = 0
    0, 0, 0, 0, // Characteristics = 0
];

#[inline]
fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn pad_4byte(out: &mut Vec<u8>) {
    let rem = out.len() & 3;
    if rem != 0 {
        out.resize(out.len() + (4 - rem), 0);
    }
}

fn push_res_header(out: &mut Vec<u8>, data_size: u32, type_id: u16, name_id: u16) {
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32_u32.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030_u16.to_le_bytes()); // MemoryFlags: MOVEABLE | PURE | DISCARDABLE
    out.extend_from_slice(&0_u16.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0_u32.to_le_bytes()); // Version
    out.extend_from_slice(&0_u32.to_le_bytes()); // Characteristics
}

/// Converts a standard Windows `.ico` file into a Win32 binary `.res` file (`RT_ICON` entries
/// `1..=N` + `RT_GROUP_ICON` entry `1`), with every resource header and payload 4-byte aligned.
///
/// # Errors
/// Returns an error description if `ico` has a malformed header, zero entries, or out-of-bounds
/// image slices.
pub fn ico_to_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < ICONDIR_LEN {
        return Err("ico file shorter than 6-byte ICONDIR header".to_owned());
    }
    let reserved = read_u16_le(ico, 0).ok_or_else(|| "truncated ICONDIR reserved".to_owned())?;
    let ico_type = read_u16_le(ico, 2).ok_or_else(|| "truncated ICONDIR type".to_owned())?;
    let count = read_u16_le(ico, 4).ok_or_else(|| "truncated ICONDIR count".to_owned())?;
    if reserved != 0 || ico_type != 1 {
        return Err(format!(
            "unsupported ICONDIR header: reserved={reserved}, type={ico_type}"
        ));
    }
    if count == 0 {
        return Err("ico contains zero icon entries".to_owned());
    }
    let dir_end = ICONDIR_LEN
        .checked_add(usize::from(count) * ICONDIRENTRY_LEN)
        .ok_or_else(|| "ico directory size overflow".to_owned())?;
    if ico.len() < dir_end {
        return Err("ico directory extends past end of file".to_owned());
    }

    let grp_len = ICONDIR_LEN + usize::from(count) * 14;
    let grp_len_u32 = u32::try_from(grp_len).map_err(|_| "group icon payload overflow")?;
    let mut grp = Vec::with_capacity(grp_len);
    grp.extend_from_slice(&0_u16.to_le_bytes());
    grp.extend_from_slice(&1_u16.to_le_bytes());
    grp.extend_from_slice(&count.to_le_bytes());

    let mut out = Vec::with_capacity(RES_NULL_HEADER.len() + ico.len() + grp_len + 512);
    out.extend_from_slice(&RES_NULL_HEADER);

    for idx in 0..usize::from(count) {
        let off = ICONDIR_LEN + idx * ICONDIRENTRY_LEN;
        let width = ico[off];
        let height = ico[off + 1];
        let color_count = ico[off + 2];
        let entry_res = ico[off + 3];
        let planes = read_u16_le(ico, off + 4).unwrap_or(1);
        let bit_count = read_u16_le(ico, off + 6).unwrap_or(32);
        let bytes_in_res =
            read_u32_le(ico, off + 8).ok_or_else(|| "truncated entry size".to_owned())?;
        let img_offset =
            read_u32_le(ico, off + 12).ok_or_else(|| "truncated entry offset".to_owned())?;

        let start = usize::try_from(img_offset).map_err(|_| "image offset overflow")?;
        let size = usize::try_from(bytes_in_res).map_err(|_| "image size overflow")?;
        let end = start
            .checked_add(size)
            .ok_or_else(|| "image range overflow".to_owned())?;
        let slice = ico
            .get(start..end)
            .ok_or_else(|| format!("ico entry {idx} range {start}..{end} out of bounds"))?;
        let res_id = u16::try_from(idx + 1).map_err(|_| "icon resource id overflow")?;

        push_res_header(&mut out, bytes_in_res, 3, res_id);
        out.extend_from_slice(slice);
        pad_4byte(&mut out);

        grp.push(width);
        grp.push(height);
        grp.push(color_count);
        grp.push(entry_res);
        grp.extend_from_slice(&planes.to_le_bytes());
        grp.extend_from_slice(&bit_count.to_le_bytes());
        grp.extend_from_slice(&bytes_in_res.to_le_bytes());
        grp.extend_from_slice(&res_id.to_le_bytes());
    }

    push_res_header(&mut out, grp_len_u32, 14, 1);
    out.extend_from_slice(&grp);
    pad_4byte(&mut out);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HLOUIS_ICO: &[u8] = include_bytes!("../../../assets/icons/hlouis-icon.ico");

    #[test]
    fn res_generator_parses_bundled_ico_with_4byte_aligned_headers() {
        let res = ico_to_res(HLOUIS_ICO).expect("convert bundled hlouis-icon.ico to .res");
        assert!(res.len() > 32);
        assert_eq!(&res[..32], &RES_NULL_HEADER);

        let mut cursor = 32usize;
        let mut rt_icons = Vec::new();
        let mut rt_group = None;
        while cursor < res.len() {
            assert_eq!(cursor & 3, 0, "record at {cursor} must be 4-byte aligned");
            let data_size = read_u32_le(&res, cursor).expect("DataSize") as usize;
            let header_size = read_u32_le(&res, cursor + 4).expect("HeaderSize") as usize;
            assert_eq!(header_size, 32);
            assert_eq!(read_u16_le(&res, cursor + 8), Some(0xFFFF));
            let type_id = read_u16_le(&res, cursor + 10).expect("type_id");
            assert_eq!(read_u16_le(&res, cursor + 12), Some(0xFFFF));
            let name_id = read_u16_le(&res, cursor + 14).expect("name_id");
            let data_start = cursor + header_size;
            let data_end = data_start + data_size;
            assert!(data_end <= res.len());
            if type_id == 3 {
                rt_icons.push((name_id, &res[data_start..data_end]));
            } else if type_id == 14 {
                rt_group = Some((name_id, &res[data_start..data_end]));
            } else {
                panic!("unexpected resource type {type_id}");
            }
            cursor = (data_end + 3) & !3;
        }
        assert_eq!(cursor, res.len());
        assert_eq!(rt_icons.len(), 7);
        for (i, (id, _)) in rt_icons.iter().enumerate() {
            assert_eq!(*id, u16::try_from(i + 1).expect("id"));
        }
        let (grp_id, grp_bytes) = rt_group.expect("RT_GROUP_ICON present");
        assert_eq!(grp_id, 1);
        assert_eq!(read_u16_le(grp_bytes, 0), Some(0));
        assert_eq!(read_u16_le(grp_bytes, 2), Some(1));
        assert_eq!(read_u16_le(grp_bytes, 4), Some(7));
        assert_eq!(grp_bytes.len(), 6 + 7 * 14);
        for (i, (_, icon_slice)) in rt_icons.iter().enumerate() {
            let entry_off = 6 + i * 14;
            let res_id = read_u16_le(grp_bytes, entry_off + 12).expect("grp res id");
            let byte_len = read_u32_le(grp_bytes, entry_off + 8).expect("grp byte len") as usize;
            assert_eq!(res_id, u16::try_from(i + 1).expect("id"));
            assert_eq!(byte_len, icon_slice.len());
        }
    }
}
