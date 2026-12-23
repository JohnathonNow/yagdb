#[cfg(not(target_arch = "wasm32"))]
fn main() {
    if let Err(error) = run() {
        eprintln!("Error importing Neo4j dump: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use std::env;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Instant;
    use yagdb::neo4j::Neo4jDump;

    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Usage: import_neo4j <input.dump> <snapshot_path> <wal_path>\n       import_neo4j --info <input.dump>\n\nImport an offline Neo4j standard/aligned dump without Java or a Neo4j server.\nOutput files must not already exist. Use a release build for large dumps.\nTemporary disk space is required for the extracted record stores.\nArrays, points and other non-native values are preserved as strings; see README.md.";
    if args.len() == 1 && (args[0] == "--help" || args[0] == "-h") {
        println!("{usage}");
        return Ok(());
    }
    let info = args.len() == 2 && args[0] == "--info";
    if !info && args.len() != 3 {
        return Err(usage.into());
    }

    fn output_path(path: &Path) -> io::Result<PathBuf> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Output must be a file path")
        })?;
        let path = parent.canonicalize()?.join(name);
        match path.symlink_metadata() {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Refusing to overwrite {}", path.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(e) => Err(e),
        }
    }

    // Validate destinations before decompressing a potentially large archive.
    let outputs = if info {
        None
    } else {
        let snapshot = output_path(Path::new(&args[1]))?;
        let wal = output_path(Path::new(&args[2]))?;
        if snapshot == wal {
            return Err("Snapshot and WAL paths must be different".into());
        }
        let snapshot_temp = tempfile::NamedTempFile::new_in(snapshot.parent().unwrap())?;
        let wal_temp = tempfile::NamedTempFile::new_in(wal.parent().unwrap())?;
        Some((snapshot, wal, snapshot_temp, wal_temp))
    };
    let started = Instant::now();
    let input = if info { &args[1] } else { &args[0] };
    let progress = |message: &str| eprintln!("[{:.1}s] {message}", started.elapsed().as_secs_f64());
    let dump = Neo4jDump::open_with_progress(input, progress)?;
    if info {
        let info = dump.info()?;
        println!(
            "Format: {}\nNodes: {} ({} record slots)\nRelationships: {} ({} record slots)",
            info.format, info.nodes, info.node_slots, info.relationships, info.relationship_slots
        );
        return Ok(());
    }
    let (snapshot, wal, mut snapshot_temp, wal_temp) = outputs.unwrap();
    progress("Writing snapshot");
    let stats = dump.write_snapshot_with_progress(snapshot_temp.as_file_mut(), progress)?;
    snapshot_temp.as_file().sync_all()?;
    wal_temp.as_file().sync_all()?;
    // Hard-link publication via persist_noclobber also checks for a destination
    // created by another process during the import.
    wal_temp.persist_noclobber(&wal)?;
    if let Err(error) = snapshot_temp.persist_noclobber(&snapshot) {
        // This WAL was created by us and is empty. A failed snapshot publication
        // must not leave a misleading partial pair of output files.
        let _ = std::fs::remove_file(&wal);
        return Err(error.into());
    }
    println!(
        "Imported {} nodes, {} relationships and {} properties in {:.2}s.\nSnapshot: {}\nWAL: {}",
        stats.nodes,
        stats.relationships,
        stats.properties,
        started.elapsed().as_secs_f64(),
        snapshot.display(),
        wal.display()
    );
    if stats.stringified_properties > 0 {
        println!(
            "Preserved {} non-native property values as strings (see README.md).",
            stats.stringified_properties
        );
    }
    Ok(())
}
