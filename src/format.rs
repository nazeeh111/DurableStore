use crate::{Error, Operation, Result};
use std::io::{BufReader, Read, Seek, SeekFrom};

pub const SEQUENCE_ERROR: &str = "record sequence mismatch";
pub const FILE_HEADER: usize = 16;
pub const RECORD_HEADER: usize = 32;
pub const MAX_KEY: usize = 1024 * 1024;
pub const MAX_VALUE: usize = 16 * 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_BATCH_OPERATIONS: usize = 1024;

// IEEE CRC-32, reflected polynomial. Precompute one byte of the same
// recurrence at compile time so replay never needs a bit loop per byte.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut crc = i as u32;
        let mut bits = 8;
        while bits > 0 {
            crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
            bits -= 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC_TABLE[(crc as u8 ^ byte) as usize];
    }
    !crc
}

pub fn file_header() -> [u8; FILE_HEADER] {
    let mut h = [0; FILE_HEADER];
    h[..8].copy_from_slice(b"DSTOR001");
    h[8..12].copy_from_slice(&1u32.to_le_bytes());
    let crc = crc32(&h[..12]);
    h[12..].copy_from_slice(&crc.to_le_bytes());
    h
}

pub fn validate(key: &[u8], value: &[u8]) -> Result<()> {
    if key.len() > MAX_KEY || value.len() > MAX_VALUE {
        return Err(Error::InvalidInput(
            "key exceeds 1 MiB or value exceeds 16 MiB",
        ));
    }
    Ok(())
}

pub fn encode(seq: u64, key: &[u8], value: Option<&[u8]>) -> Result<Vec<u8>> {
    let payload = value.unwrap_or_default();
    validate(key, payload)?;
    let mut record = vec![0; RECORD_HEADER + key.len() + payload.len()];
    record[..4].copy_from_slice(b"DSR1");
    record[4] = u8::from(value.is_none());
    record[8..16].copy_from_slice(&seq.to_le_bytes());
    record[16..20].copy_from_slice(&(key.len() as u32).to_le_bytes());
    record[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    record[32..32 + key.len()].copy_from_slice(key);
    record[32 + key.len()..].copy_from_slice(payload);
    let crc = crc32(&record[32..]);
    record[24..28].copy_from_slice(&crc.to_le_bytes());
    let crc = crc32(&record[..28]);
    record[28..32].copy_from_slice(&crc.to_le_bytes());
    Ok(record)
}

pub fn encode_batch(seq: u64, operations: &[Operation<'_>]) -> Result<Vec<u8>> {
    if operations.is_empty() || operations.len() > MAX_BATCH_OPERATIONS {
        return Err(Error::InvalidInput("batch must contain 1..1024 operations"));
    }
    let mut payload_len = 4usize; // Operation count.
    for operation in operations {
        let (key, value) = operation.parts();
        let value = value.unwrap_or_default();
        validate(key, value)?;
        payload_len = payload_len
            .checked_add(9)
            .and_then(|n| n.checked_add(key.len()))
            .and_then(|n| n.checked_add(value.len()))
            .ok_or(Error::InvalidInput("batch exceeds 32 MiB"))?;
        if payload_len > MAX_BATCH_BYTES {
            return Err(Error::InvalidInput("batch exceeds 32 MiB"));
        }
    }
    let mut record = Vec::with_capacity(RECORD_HEADER + payload_len);
    record.resize(RECORD_HEADER, 0);
    record[..4].copy_from_slice(b"DSR1");
    record[4] = 2;
    record[8..16].copy_from_slice(&seq.to_le_bytes());
    record[20..24].copy_from_slice(&(payload_len as u32).to_le_bytes());
    record.extend_from_slice(&(operations.len() as u32).to_le_bytes());
    for operation in operations {
        let (key, value) = operation.parts();
        record.push(u8::from(value.is_none()));
        let value = value.unwrap_or_default();
        record.extend_from_slice(&(key.len() as u32).to_le_bytes());
        record.extend_from_slice(&(value.len() as u32).to_le_bytes());
        record.extend_from_slice(key);
        record.extend_from_slice(value);
    }
    let payload_crc = crc32(&record[RECORD_HEADER..]);
    record[24..28].copy_from_slice(&payload_crc.to_le_bytes());
    let header_crc = crc32(&record[..28]);
    record[28..32].copy_from_slice(&header_crc.to_le_bytes());
    Ok(record)
}

fn decode_batch(payload: &[u8]) -> std::result::Result<Vec<Operation<'_>>, &'static str> {
    let invalid = "invalid batch payload";
    if payload.len() < 4 {
        return Err(invalid);
    }
    let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
    if count == 0 || count > MAX_BATCH_OPERATIONS {
        return Err(invalid);
    }
    let mut operations = Vec::with_capacity(count);
    let mut at = 4;
    for _ in 0..count {
        if payload.len() - at < 9 {
            return Err(invalid);
        }
        let tag = payload[at];
        let key_len = u32::from_le_bytes(payload[at + 1..at + 5].try_into().unwrap()) as usize;
        let value_len = u32::from_le_bytes(payload[at + 5..at + 9].try_into().unwrap()) as usize;
        at += 9;
        if tag > 1
            || key_len > MAX_KEY
            || value_len > MAX_VALUE
            || (tag == 1 && value_len != 0)
            || key_len
                .checked_add(value_len)
                .is_none_or(|n| n > payload.len() - at)
        {
            return Err(invalid);
        }
        let key = &payload[at..at + key_len];
        at += key_len;
        let value = &payload[at..at + value_len];
        at += value_len;
        operations.push(if tag == 0 {
            Operation::Put(key, value)
        } else {
            Operation::Delete(key)
        });
    }
    if at != payload.len() {
        return Err(invalid);
    }
    Ok(operations)
}

pub struct Scan {
    pub entries: std::collections::BTreeMap<Vec<u8>, Vec<u8>>,
    pub records: u64,
    pub valid_bytes: u64,
    pub tail_bytes: u64,
}

#[derive(Default)]
pub struct ScanSummary {
    pub records: u64,
    pub valid_bytes: u64,
    pub tail_bytes: u64,
    pub log_bytes: u64,
}

// One decoder owns header, checksum, sequence and complete-batch validation.
// The callback receives only fully validated records; it cannot retain borrows.
pub fn scan_records<R: Read + Seek>(
    reader: &mut R,
    summary: &mut ScanSummary,
    mut consume: impl FnMut(u64, &[Operation<'_>]),
) -> Result<()> {
    // Group small header and payload reads. Writers seek to EOF after scanning.
    let mut reader = BufReader::new(reader);
    let len = reader.seek(SeekFrom::End(0))?;
    *summary = ScanSummary {
        log_bytes: len,
        ..Default::default()
    };
    reader.rewind()?;
    if len < FILE_HEADER as u64 {
        return Err(Error::Corruption {
            offset: 0,
            reason: "incomplete file header",
        });
    }
    let mut header = [0; FILE_HEADER];
    reader.read_exact(&mut header)?;
    if header != file_header() {
        return Err(Error::Corruption {
            offset: 0,
            reason: "bad file header or unsupported version",
        });
    }
    summary.valid_bytes = FILE_HEADER as u64;
    while summary.valid_bytes < len {
        let at = summary.valid_bytes;
        if len - at < RECORD_HEADER as u64 {
            break;
        }
        let mut h = [0; RECORD_HEADER];
        reader.read_exact(&mut h)?;
        let corrupt = |reason| Error::Corruption { offset: at, reason };
        if &h[..4] != b"DSR1" || h[5..8] != [0, 0, 0] || h[4] > 2 {
            return Err(corrupt("invalid record header"));
        }
        let u32_at = |i| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        if crc32(&h[..28]) != u32_at(28) {
            return Err(corrupt("record header checksum mismatch"));
        }
        let seq = u64::from_le_bytes(h[8..16].try_into().unwrap());
        if summary.records.checked_add(1) != Some(seq) {
            return Err(corrupt(SEQUENCE_ERROR));
        }
        let key_len = u32_at(16) as usize;
        let val_len = u32_at(20) as usize;
        let lengths_valid = match h[4] {
            0 => key_len <= MAX_KEY && val_len <= MAX_VALUE,
            1 => key_len <= MAX_KEY && val_len == 0,
            2 => key_len == 0 && (4..=MAX_BATCH_BYTES).contains(&val_len),
            _ => unreachable!(),
        };
        if !lengths_valid {
            return Err(corrupt("invalid record lengths"));
        }
        let payload_len = key_len + val_len;
        if len - at - (RECORD_HEADER as u64) < payload_len as u64 {
            break;
        }
        let mut payload = vec![0; payload_len];
        reader.read_exact(&mut payload)?;
        if crc32(&payload) != u32_at(24) {
            return Err(corrupt("payload checksum mismatch"));
        }
        match h[4] {
            0 => consume(
                seq,
                &[Operation::Put(&payload[..key_len], &payload[key_len..])],
            ),
            1 => consume(seq, &[Operation::Delete(&payload[..key_len])]),
            2 => {
                let operations = decode_batch(&payload).map_err(corrupt)?;
                consume(seq, &operations);
            }
            _ => unreachable!(),
        }
        summary.records = seq;
        summary.valid_bytes += RECORD_HEADER as u64 + payload_len as u64;
    }
    summary.tail_bytes = len - summary.valid_bytes;
    Ok(())
}

pub fn scan<R: Read + Seek>(reader: &mut R) -> Result<Scan> {
    let mut entries = std::collections::BTreeMap::new();
    let mut summary = ScanSummary::default();
    scan_records(reader, &mut summary, |_, operations| {
        crate::apply(&mut entries, operations)
    })?;
    Ok(Scan {
        entries,
        records: summary.records,
        valid_bytes: summary.valid_bytes,
        tail_bytes: summary.tail_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc_known_vectors() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_eq!(crc32(b""), 0);
    }
    #[test]
    fn rejects_checked_oversized_lengths() {
        let mut bytes = file_header().to_vec();
        let mut rec = encode(1, b"a", Some(b"b")).unwrap();
        rec[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        let crc = crc32(&rec[..28]);
        rec[28..32].copy_from_slice(&crc.to_le_bytes());
        bytes.extend(rec);
        assert!(matches!(
            scan(&mut std::io::Cursor::new(bytes)),
            Err(Error::Corruption {
                reason: "invalid record lengths",
                ..
            })
        ));
    }
}
