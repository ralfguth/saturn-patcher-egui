use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use md5::{Digest, Md5};
use qbsdiff::Bspatch;
use zip::ZipArchive;

const SECTOR_RAW: u64 = 2352;
const SECTOR_DATA: usize = 2048;
const DATA_OFF: usize = 0x10;
const EDC_OFF: usize = 0x810;
const ECC_OFF: usize = 0x81C;
const ECC_P_END: usize = 0x8C8;
const ECC_Q_END: usize = 0x930;

/// One file entry inside a .ssp.
#[derive(Clone)]
pub struct SspPatch {
    pub filename: String,
    pub patch: Vec<u8>,
    /// MD5 (hex, uppercase) of the *expected source file* — what bsdiff needs as input.
    pub expected_source_md5: String,
}

/// Parsed .ssp.
#[derive(Clone)]
pub struct Ssp {
    pub patches: Vec<SspPatch>,
    pub version: Option<String>,
}

/// Progress events emitted during `apply_ssp`.
#[derive(Clone, Debug)]
pub enum Progress {
    Start {
        filename: String,
        lba: u64,
        size: u64,
    },
    SourceVerified {
        filename: String,
    },
    Patched {
        filename: String,
        bytes_written: usize,
    },
    Done,
}

pub fn load_ssp(path: &Path) -> Result<Ssp> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut z = ZipArchive::new(f)?;

    let mut md5_txt = String::new();
    z.by_name("changes.md5")?.read_to_string(&mut md5_txt)?;
    let mut expected = HashMap::new();
    for line in md5_txt.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (name, hash) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("bad changes.md5 line: {}", line))?;
        expected.insert(name.trim().to_string(), hash.trim().to_string().to_uppercase());
    }

    let names: Vec<String> = (0..z.len())
        .map(|i| z.by_index(i).unwrap().name().to_string())
        .collect();
    let mut patches = Vec::new();
    for name in &names {
        if let Some(stripped) = name.strip_suffix("._DFR") {
            let mut e = z.by_name(name)?;
            let mut buf = Vec::new();
            e.read_to_end(&mut buf)?;
            let md5 = expected
                .get(stripped)
                .cloned()
                .ok_or_else(|| anyhow!("no MD5 in changes.md5 for {}", stripped))?;
            patches.push(SspPatch {
                filename: stripped.to_string(),
                patch: buf,
                expected_source_md5: md5,
            });
        }
    }
    patches.sort_by(|a, b| a.filename.cmp(&b.filename));

    let version = z
        .by_name("version.txt")
        .ok()
        .and_then(|mut e| {
            let mut s = String::new();
            e.read_to_string(&mut s).ok()?;
            Some(s.trim().to_string())
        });

    Ok(Ssp { patches, version })
}

pub fn apply_ssp(
    ssp: &Ssp,
    bin_path: &Path,
    mut on_progress: impl FnMut(Progress),
) -> Result<()> {
    let mut bin = OpenOptions::new()
        .read(true)
        .write(true)
        .open(bin_path)
        .with_context(|| format!("opening {}", bin_path.display()))?;

    let root_entries = read_root_dir(&mut bin)?;
    let ecc = EccEdc::new();

    for p in &ssp.patches {
        let entry = root_entries
            .get(&p.filename)
            .ok_or_else(|| anyhow!("'{}' not found in ISO root", p.filename))?;
        on_progress(Progress::Start {
            filename: p.filename.clone(),
            lba: entry.lba,
            size: entry.size,
        });

        let original = read_iso_file(&mut bin, entry.lba, entry.size as usize)?;
        let got = md5_hex(&original).to_uppercase();
        if got != p.expected_source_md5 {
            bail!(
                "{}: source MD5 mismatch (got {}, want {}) — wrong base or already patched",
                p.filename,
                got,
                p.expected_source_md5
            );
        }
        on_progress(Progress::SourceVerified {
            filename: p.filename.clone(),
        });

        let mut patched: Vec<u8> = Vec::with_capacity(entry.size as usize);
        Bspatch::new(&p.patch)
            .map_err(|e| anyhow!("bsdiff parse for {}: {}", p.filename, e))?
            .apply(&original, &mut patched)
            .map_err(|e| anyhow!("bsdiff apply for {}: {}", p.filename, e))?;

        if patched.len() != original.len() {
            bail!(
                "{}: patched size {} != original {}, in-place rewrite not supported",
                p.filename,
                patched.len(),
                original.len()
            );
        }

        write_iso_file(&mut bin, entry.lba, &patched, &ecc)?;
        on_progress(Progress::Patched {
            filename: p.filename.clone(),
            bytes_written: patched.len(),
        });
    }

    bin.sync_all()?;
    on_progress(Progress::Done);
    Ok(())
}

#[derive(Debug, Clone)]
struct DirEntry {
    lba: u64,
    size: u64,
}

fn read_root_dir(bin: &mut File) -> Result<HashMap<String, DirEntry>> {
    let pvd_payload = read_payload(bin, 16, 1)?;
    if &pvd_payload[1..6] != b"CD001" {
        bail!("not an ISO9660 image (no CD001 at LBA 16)");
    }
    if pvd_payload[0] != 0x01 {
        bail!("LBA 16 is not the PVD (type {})", pvd_payload[0]);
    }
    let root_rec = &pvd_payload[156..156 + 34];
    let root_lba = u32::from_le_bytes(root_rec[2..6].try_into().unwrap()) as u64;
    let root_size = u32::from_le_bytes(root_rec[10..14].try_into().unwrap()) as u64;

    let n_sectors = root_size.div_ceil(SECTOR_DATA as u64);
    let dir_data = read_payload(bin, root_lba, n_sectors as usize)?;
    parse_dir_records(&dir_data[..root_size as usize])
}

fn parse_dir_records(buf: &[u8]) -> Result<HashMap<String, DirEntry>> {
    let mut out = HashMap::new();
    let mut pos = 0;
    while pos < buf.len() {
        let rec_len = buf[pos] as usize;
        if rec_len == 0 {
            let next = ((pos / SECTOR_DATA) + 1) * SECTOR_DATA;
            if next >= buf.len() {
                break;
            }
            pos = next;
            continue;
        }
        if pos + rec_len > buf.len() {
            break;
        }
        let rec = &buf[pos..pos + rec_len];
        let lba = u32::from_le_bytes(rec[2..6].try_into().unwrap()) as u64;
        let size = u32::from_le_bytes(rec[10..14].try_into().unwrap()) as u64;
        let flags = rec[25];
        let name_len = rec[32] as usize;
        let name_bytes = &rec[33..33 + name_len];
        if !(name_len == 1 && (name_bytes[0] == 0x00 || name_bytes[0] == 0x01)) {
            let is_dir = flags & 0x02 != 0;
            if !is_dir {
                let name = std::str::from_utf8(name_bytes)?;
                let name = name.split(';').next().unwrap_or(name);
                out.insert(name.to_string(), DirEntry { lba, size });
            }
        }
        pos += rec_len;
    }
    Ok(out)
}

fn read_payload(bin: &mut File, lba: u64, n_sectors: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(n_sectors * SECTOR_DATA);
    let mut sector = [0u8; SECTOR_RAW as usize];
    for i in 0..n_sectors {
        bin.seek(SeekFrom::Start((lba + i as u64) * SECTOR_RAW))?;
        bin.read_exact(&mut sector)?;
        out.extend_from_slice(&sector[DATA_OFF..DATA_OFF + SECTOR_DATA]);
    }
    Ok(out)
}

fn read_iso_file(bin: &mut File, lba: u64, size: usize) -> Result<Vec<u8>> {
    let n = size.div_ceil(SECTOR_DATA);
    let mut payload = read_payload(bin, lba, n)?;
    payload.truncate(size);
    Ok(payload)
}

fn write_iso_file(bin: &mut File, lba: u64, data: &[u8], ecc: &EccEdc) -> Result<()> {
    let n = data.len().div_ceil(SECTOR_DATA);
    let mut sector = [0u8; SECTOR_RAW as usize];
    for i in 0..n {
        let off = (lba + i as u64) * SECTOR_RAW;
        bin.seek(SeekFrom::Start(off))?;
        bin.read_exact(&mut sector)?;

        let start = i * SECTOR_DATA;
        let end = (start + SECTOR_DATA).min(data.len());
        let chunk = end - start;
        sector[DATA_OFF..DATA_OFF + chunk].copy_from_slice(&data[start..end]);
        if chunk < SECTOR_DATA {
            sector[DATA_OFF + chunk..DATA_OFF + SECTOR_DATA].fill(0);
        }

        let edc = ecc.generate_edc(&sector[..EDC_OFF]);
        sector[EDC_OFF..EDC_OFF + 4].copy_from_slice(&edc.to_le_bytes());
        sector[EDC_OFF + 4..ECC_OFF].fill(0);

        let address: [u8; 4] = sector[0x0C..0x10].try_into().unwrap();
        {
            let (left, right) = sector.split_at_mut(ECC_OFF);
            ecc.generate_ecc_pq(
                &address,
                &left[DATA_OFF..],
                &mut right[..ECC_P_END - ECC_OFF],
                86,
                24,
                2,
                86,
            );
        }
        {
            let (left, right) = sector.split_at_mut(ECC_P_END);
            ecc.generate_ecc_pq(
                &address,
                &left[DATA_OFF..],
                &mut right[..ECC_Q_END - ECC_P_END],
                52,
                43,
                86,
                88,
            );
        }

        bin.seek(SeekFrom::Start(off))?;
        bin.write_all(&sector)?;
    }
    Ok(())
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    let out = h.finalize();
    let mut s = String::with_capacity(32);
    for b in out.iter() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

// EDC/ECC primitives ported from ecmlib (MIT) — Neill Corlett's ECM algorithms.
struct EccEdc {
    ecc_f_lut: [u8; 256],
    ecc_b_lut: [u8; 256],
    edc_lut: [u32; 256],
}

impl EccEdc {
    fn new() -> Self {
        let mut ecc_f_lut = [0u8; 256];
        let mut ecc_b_lut = [0u8; 256];
        let mut edc_lut = [0u32; 256];
        for i in 0..256usize {
            let mut edc = i as u32;
            let j = ((i << 1) ^ if (i & 0x80) != 0 { 0x11D } else { 0 }) & 0xFF;
            ecc_f_lut[i] = j as u8;
            ecc_b_lut[i ^ j] = i as u8;
            for _ in 0..8 {
                edc = (edc >> 1) ^ if (edc & 1) != 0 { 0xD8018001 } else { 0 };
            }
            edc_lut[i] = edc;
        }
        Self {
            ecc_f_lut,
            ecc_b_lut,
            edc_lut,
        }
    }

    fn generate_edc(&self, data: &[u8]) -> u32 {
        let mut edc: u32 = 0;
        for &b in data {
            edc = (edc >> 8) ^ self.edc_lut[((edc ^ b as u32) & 0xFF) as usize];
        }
        edc
    }

    fn generate_ecc_pq(
        &self,
        address: &[u8],
        data: &[u8],
        ecc: &mut [u8],
        major_count: usize,
        minor_count: usize,
        major_mult: usize,
        minor_inc: usize,
    ) {
        let size = major_count * minor_count;
        for major in 0..major_count {
            let mut index = (major >> 1) * major_mult + (major & 1);
            let mut ecc_a: u8 = 0;
            let mut ecc_b: u8 = 0;
            for _ in 0..minor_count {
                let temp = if index < 4 {
                    address[index]
                } else {
                    data[index - 4]
                };
                index += minor_inc;
                if index >= size {
                    index -= size;
                }
                ecc_b ^= temp;
                ecc_a = self.ecc_f_lut[(ecc_a ^ temp) as usize];
            }
            ecc_a = self.ecc_b_lut[(self.ecc_f_lut[ecc_a as usize] ^ ecc_b) as usize];
            ecc[major] = ecc_a;
            ecc[major + major_count] = ecc_a ^ ecc_b;
        }
    }
}
