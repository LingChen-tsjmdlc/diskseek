use super::*;
use crate::index::snapshot::JournalPosition;

const FSCTL_QUERY_FILE_LAYOUT: u32 = 0x0009_0277;
const INCLUDE_STREAMS_AND_BASIC_INFO: u32 = 0x34;
const RESTART: u32 = 1;
const NON_ORDINARY: u32 = 0x400 | 0x1000 | 0x0040_0000;
const DATA_ATTRIBUTE: u32 = 0x80;

pub(crate) struct FileLayout {
    pub id: u64,
    pub creation: i64,
    pub write_time: i64,
    pub usn: u64,
    pub size: u64,
    pub directory: bool,
}

struct VolumeHandle(Handle);

impl Drop for VolumeHandle {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

/// 读取属于同一卷和日志代的 NTFS 文件编号、时间及主数据流大小。
pub(crate) fn stream_file_layout(
    position: &JournalPosition,
    mut emit: impl FnMut(FileLayout) -> Result<()>,
) -> Result<()> {
    use std::ptr::null_mut;
    let path = wide(position.volume_id.trim_end_matches('\\'));
    let handle = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_ALL, null_mut(), OPEN_EXISTING, 0, null_mut()) };
    if handle as isize == -1 {
        return Err(AppError::new("DISK_INDEX", "打不开卷的文件属性表"));
    }
    let volume = VolumeHandle(handle);
    let check_journal = || -> Result<u64> {
        let mut journal = [0_u8; 56];
        if ioctl(volume.0, FSCTL_QUERY_USN_JOURNAL, &mut [], &mut journal, false)? < journal.len()
            || u64_at(&journal, 0) != position.journal_id
        {
            return Err(AppError::new("NEED_FULL_RESCAN", "读取属性时磁盘日志已更换"));
        }
        Ok(u64_at(&journal, 24))
    };
    let least_usn = check_journal()?;
    // The control code requires aligned buffers, including on platforms whose
    // allocator does not guarantee it for Vec<u8>.
    let mut input = [0_u64; 4];
    let mut output = vec![0_u64; 2 * 1024 * 1024 / 8];
    let input = unsafe { std::slice::from_raw_parts_mut(input.as_mut_ptr().cast::<u8>(), 32) };
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.as_mut_ptr().cast::<u8>(), output.len() * 8) };
    let mut flags = INCLUDE_STREAMS_AND_BASIC_INFO | RESTART;
    loop {
        input[4..8].copy_from_slice(&flags.to_le_bytes());
        let used = ioctl(volume.0, FSCTL_QUERY_FILE_LAYOUT, input, bytes, true)?;
        if used == 0 { break; }
        let valid = bytes.get(..used).filter(|buf| buf.len() >= 16 && u32_at(buf, 8) & 1 != 0)
            .ok_or_else(invalid_layout)?;
        let entries = u32_at(valid, 0);
        if entries == 0 { break; }
        let mut offset = u32_at(valid, 4) as usize;
        for i in 0..entries {
            let entry = valid.get(offset..).filter(|entry| entry.len() >= 40 && offset >= 16)
                .ok_or_else(invalid_layout)?;
            let next = u32_at(entry, 4) as usize;
            let entry = if next == 0 && i + 1 == entries { entry } else {
                entry.get(..next).filter(|entry| entry.len() >= 40).ok_or_else(invalid_layout)?
            };
            if let Some(metadata) = parse_layout(entry, least_usn) { emit(metadata)?; }
            offset += next;
        }
        flags = INCLUDE_STREAMS_AND_BASIC_INFO;
    }
    check_journal()?;
    Ok(())
}

fn invalid_layout() -> AppError { AppError::new("DISK_INDEX", "磁盘文件属性表的布局无效") }

fn parse_layout(entry: &[u8], least_usn: u64) -> Option<FileLayout> {
    if u32_at(entry, 0) != 1 { return None; }
    let flags = u32_at(entry, 12);
    let id = u64_at(entry, 16);
    let extra = u32_at(entry, 32) as usize;
    let record = entry.get(extra..extra + u32_at(entry, 36) as usize)?;
    if flags & NON_ORDINARY != 0 || id == 0 || extra < 40 || record.len() < 56 { return None; }
    let creation = u64_at(record, 0) as i64;
    let write_time = u64_at(record, 16) as i64;
    let usn = u64_at(record, 48);
    let directory = flags & FILE_ATTRIBUTE_DIRECTORY != 0;
    if creation <= 0 || write_time <= 0 || usn == 0 || usn < least_usn || usn > i64::MAX as u64
        || (u32_at(record, 32) ^ flags) & (NON_ORDINARY | FILE_ATTRIBUTE_DIRECTORY) != 0
    {
        return None;
    }
    let size = if directory { 0 } else { unnamed_stream_size(entry)? };
    Some(FileLayout { id, creation, write_time, usn, size, directory })
}

fn unnamed_stream_size(entry: &[u8]) -> Option<u64> {
    let mut offset = u32_at(entry, 28) as usize;
    while offset >= 40 {
        let stream = entry.get(offset..).filter(|stream| stream.len() >= 48)?;
        let next = u32_at(stream, 4) as usize;
        let len = u32_at(stream, 44) as usize;
        let stream = if next == 0 { stream } else { stream.get(..next).filter(|s| s.len() >= 48)? };
        let unnamed = b":\0:\0$\0D\0A\0T\0A\0";
        if u32_at(stream, 36) == DATA_ATTRIBUTE
            && (len == 0 || stream.get(48..48 + len) == Some(unnamed.as_slice()))
        {
            return Some(u64_at(stream, 24)).filter(|size| *size <= i64::MAX as u64);
        }
        if next == 0 { break; }
        offset += next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ordinary_files_with_an_unnamed_data_stream_get_metadata() {
        let mut entry = [0_u8; 160];
        entry[..4].copy_from_slice(&1_u32.to_le_bytes());
        entry[16..24].copy_from_slice(&17_u64.to_le_bytes());
        entry[28..32].copy_from_slice(&96_u32.to_le_bytes());
        entry[32..36].copy_from_slice(&40_u32.to_le_bytes());
        entry[36..40].copy_from_slice(&56_u32.to_le_bytes());
        entry[40..48].copy_from_slice(&20_u64.to_le_bytes());
        entry[56..64].copy_from_slice(&30_u64.to_le_bytes());
        entry[88..96].copy_from_slice(&42_u64.to_le_bytes());
        entry[120..128].copy_from_slice(&200_u64.to_le_bytes());
        entry[132..136].copy_from_slice(&DATA_ATTRIBUTE.to_le_bytes());
        let file = parse_layout(&entry, 30).unwrap();
        assert_eq!((file.id, file.creation, file.write_time, file.usn, file.size), (17, 20, 30, 42, 200));
        assert!(parse_layout(&entry, 43).is_none());
        entry[140..144].copy_from_slice(&4_u32.to_le_bytes());
        entry[144..148].copy_from_slice(b"x\0x\0");
        assert!(parse_layout(&entry, 30).is_none());
        entry[140..144].fill(0);
        entry[12..16].copy_from_slice(&0x400_u32.to_le_bytes());
        assert!(parse_layout(&entry, 30).is_none());
    }
}
