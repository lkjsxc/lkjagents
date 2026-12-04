//! Sparse line positions in a private, disposable disk index.
use crew_records::{ParseCursor, Parser};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, OpenOptionsExt},
};

type Position = (u64, u64, Option<ParseCursor>);
const WIDTH: usize = 17;

pub(crate) enum Checkpoints {
    Memory(Vec<Position>),
    Disk { file: File, len: u64 },
}

impl Checkpoints {
    pub fn memory() -> Self {
        Self::Memory(Vec::new())
    }

    pub fn disk() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_TMPFILE | libc::O_CLOEXEC)
            .open(std::env::temp_dir())?;
        Ok(Self::Disk { file, len: 0 })
    }

    pub fn truncate(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(entries) => entries.clear(),
            Self::Disk { file, len } => {
                file.set_len(0)?;
                *len = 0;
            }
        }
        Ok(())
    }

    pub fn push(&mut self, (line, offset, cursor): Position) -> io::Result<()> {
        match self {
            Self::Memory(entries) => entries.push((line, offset, cursor)),
            Self::Disk { file, len } => {
                let mut bytes = [0; WIDTH];
                bytes[..8].copy_from_slice(&line.to_le_bytes());
                bytes[8..16].copy_from_slice(&offset.to_le_bytes());
                bytes[16] = cursor.map_or(0, ParseCursor::encode);
                file.write_all_at(&bytes, *len * WIDTH as u64)?;
                *len += 1;
            }
        }
        Ok(())
    }

    pub fn save(&mut self, parser: &Option<Parser>, pending: &[u8]) -> io::Result<()> {
        let Self::Disk { file, len } = self else {
            unreachable!()
        };
        let offset = *len * WIDTH as u64;
        let parser = serde_json::to_vec(parser).map_err(io::Error::other)?;
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&(parser.len() as u32).to_le_bytes())?;
        file.write_all(&parser)?;
        file.write_all(pending)
    }

    pub fn load(&mut self) -> io::Result<(Option<Parser>, Vec<u8>)> {
        let Self::Disk { file, len } = self else {
            unreachable!()
        };
        let offset = *len * WIDTH as u64;
        file.seek(SeekFrom::Start(offset))?;
        let mut size = [0; 4];
        file.read_exact(&mut size)?;
        let mut encoded = vec![0; u32::from_le_bytes(size) as usize];
        file.read_exact(&mut encoded)?;
        let parser = serde_json::from_slice(&encoded).map_err(io::Error::other)?;
        let pending_len = file.metadata()?.len() - offset - 4 - encoded.len() as u64;
        let mut pending = vec![0; pending_len as usize];
        file.read_exact(&mut pending)?;
        file.set_len(offset)?;
        Ok((parser, pending))
    }

    pub fn before(&self, line: u64) -> io::Result<Position> {
        const FIRST: Position = (1, 0, None);
        match self {
            Self::Memory(entries) => Ok(entries
                .partition_point(|entry| entry.0 <= line)
                .checked_sub(1)
                .map_or(FIRST, |index| entries[index])),
            Self::Disk { file, len } => {
                let (mut low, mut high) = (0, *len);
                let mut position = FIRST;
                while low < high {
                    let middle = low + (high - low) / 2;
                    let mut bytes = [0; WIDTH];
                    file.read_exact_at(&mut bytes, middle * WIDTH as u64)?;
                    let number = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                    if number <= line {
                        position = (
                            number,
                            u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                            ParseCursor::decode(bytes[16]),
                        );
                        low = middle + 1;
                    } else {
                        high = middle;
                    }
                }
                Ok(position)
            }
        }
    }
}
