use std::{
    env,
    io::{Cursor, Write},
    path::{Path, PathBuf},
};

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");

    // Generate the config schema served at /v1/schema for `goldboot lsp`
    let workspace_root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut analyzer = roniker::RustAnalyzer::new();

    for dir in ["os", "options", "steps"] {
        for entry in walkdir::WalkDir::new(workspace_root.join("src/builder").join(dir))
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
        {
            let _ = analyzer.add_file(entry.path());
        }
    }

    // The types that configs use from other crates. A URL is written as a
    // string, and of goldboot-image's types only the architecture is needed.
    analyzer.add_type_alias("url::Url", "String");
    let image_lib = workspace_root.join("../goldboot-image/src/lib.rs");
    let mut image_types = roniker::RustAnalyzer::new();
    image_types
        .add_source_with_prefix(
            "goldboot_image",
            &std::fs::read_to_string(&image_lib).expect("Failed to read goldboot-image"),
        )
        .expect("Failed to parse goldboot-image");
    analyzer.add_type(
        image_types
            .remove_type("goldboot_image::ImageArch")
            .expect("goldboot-image has no ImageArch"),
    );

    let json = serde_json::to_string(&analyzer).expect("Failed to serialize RustAnalyzer");
    let dest = PathBuf::from(&out_dir).join("rust_analyzer.json");
    std::fs::write(&dest, json).expect("Failed to write rust_analyzer.json");

    build_agent_image(&workspace_root.join("assets/agent"), Path::new(&out_dir));

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../models");
    println!("cargo:rerun-if-changed=src/builder/os");
    println!("cargo:rerun-if-changed=src/builder/options");
    println!("cargo:rerun-if-changed=src/builder/steps");
    println!("cargo:rerun-if-changed=../goldboot-image/src/lib.rs");
    println!("cargo:rerun-if-changed=assets/agent");
}

/// Every file is dated the start of the DOS epoch, so the image only changes
/// when its files do.
#[derive(Debug)]
struct EpochTime;

impl fatfs::TimeProvider for EpochTime {
    fn get_current_date(&self) -> fatfs::Date {
        fatfs::Date {
            year: 1980,
            month: 1,
            day: 1,
        }
    }

    fn get_current_date_time(&self) -> fatfs::DateTime {
        fatfs::DateTime {
            date: self.get_current_date(),
            time: fatfs::Time {
                hour: 0,
                min: 0,
                sec: 0,
                millis: 0,
            },
        }
    }
}

static EPOCH_TIME: EpochTime = EpochTime;

/// Put goldboot-agent's binaries and Windows launcher (`assets/agent`) in a
/// gzipped FAT16 image, which build VMs get as a drive, and list the binaries
/// for the registry to check against.
fn build_agent_image(assets: &Path, out_dir: &Path) {
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(assets)
        .expect("Failed to read assets/agent")
        .map(|entry| entry.expect("Failed to read assets/agent"))
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| !name.starts_with('.'))
        .map(|name| {
            let mut content = std::fs::read(assets.join(&name)).expect("Failed to read agent file");
            // Batch files want CRLF however git checked them out
            if name.ends_with(".cmd") {
                content = String::from_utf8(content)
                    .expect("Batch files must be UTF-8")
                    .replace("\r\n", "\n")
                    .replace('\n', "\r\n")
                    .into_bytes();
            }
            (name, content)
        })
        .collect();
    files.sort();

    let binaries: Vec<&str> = files
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| name.starts_with("agent-"))
        .collect();
    if binaries.is_empty() {
        println!(
            "cargo:warning=No goldboot-agent binaries in assets/agent; builds that need the \
             agent will fail. See goldboot-agent/README.md."
        );
    }
    std::fs::write(out_dir.join("agent_binaries.rs"), format!("&{binaries:?}"))
        .expect("Failed to write agent_binaries.rs");

    // FAT16 needs at least 4085 clusters, which at the 1 KiB clusters fatfs
    // picks for small volumes is a little over 4 MiB
    const MIB: u64 = 1024 * 1024;
    let content: u64 = files.iter().map(|(_, c)| c.len() as u64 + 2048).sum();
    let size = (content + content / 8 + MIB)
        .max(8 * MIB)
        .next_multiple_of(MIB);

    let mut image = Cursor::new(vec![0u8; size as usize]);
    fatfs::format_volume(
        &mut image,
        fatfs::FormatVolumeOptions::new()
            .fat_type(fatfs::FatType::Fat16)
            .volume_id(0x60_1d_b0_07)
            .volume_label(*b"GOLDBOOT   "),
    )
    .expect("Failed to format the agent image");
    image.set_position(0);
    {
        let fs = fatfs::FileSystem::new(
            &mut image,
            fatfs::FsOptions::new().time_provider(&EPOCH_TIME),
        )
        .expect("Failed to open the agent image");
        assert_eq!(fs.fat_type(), fatfs::FatType::Fat16);
        // Everything goes in the root directory: fatfs gives the `.` and
        // `..` entries of directories it creates long names, which fsck.fat
        // considers corrupt
        for (name, content) in &files {
            fs.root_dir()
                .create_file(name)
                .and_then(|mut file| file.write_all(content))
                .unwrap_or_else(|e| panic!("Failed to write {name} to the agent image: {e}"));
        }
        fs.unmount().expect("Failed to finish the agent image");
    }

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(image.get_ref())
        .expect("Failed to compress the agent image");
    std::fs::write(
        out_dir.join("agent.img.gz"),
        gz.finish().expect("Failed to compress the agent image"),
    )
    .expect("Failed to write agent.img.gz");
}
