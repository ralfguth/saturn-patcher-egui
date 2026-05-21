use std::path::PathBuf;

use anyhow::Result;
use saturn_patcher::{Progress, apply_ssp, load_ssp};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: {} <patch.ssp> <track1.bin>", args[0]);
        std::process::exit(2);
    }
    let ssp_path = PathBuf::from(&args[1]);
    let bin_path = PathBuf::from(&args[2]);

    println!(">> reading {}", ssp_path.display());
    let ssp = load_ssp(&ssp_path)?;
    if let Some(v) = &ssp.version {
        println!("   ssp version: {}", v);
    }
    println!("   {} file(s) to patch:", ssp.patches.len());
    for p in &ssp.patches {
        println!("     - {} (md5 {})", p.filename, p.expected_source_md5);
    }

    println!(">> applying to {}", bin_path.display());
    apply_ssp(&ssp, &bin_path, |ev| match ev {
        Progress::Start { filename, lba, size } => {
            println!(">> {}: LBA {}, {} bytes", filename, lba, size);
        }
        Progress::SourceVerified { .. } => {
            println!("   source md5 ok");
        }
        Progress::Patched { bytes_written, .. } => {
            println!("   wrote {} bytes back, EDC/ECC regenerated", bytes_written);
        }
        Progress::Done => {
            println!(">> done.");
        }
    })?;

    Ok(())
}
