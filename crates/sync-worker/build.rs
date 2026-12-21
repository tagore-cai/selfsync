use std::env;
use std::path::{Path, PathBuf};

use heck::ToUpperCamelCase;
use prost_types::FileDescriptorSet;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Reuse the exact same .proto files as sync-server so the generated types
    // stay byte-for-byte protocol compatible. No proto duplication.
    let proto_dir = PathBuf::from("../sync-server/proto");
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);

    // Use the vendored protoc so builds don't depend on a system installation.
    // SAFETY: single-threaded build script; no other threads read the env here.
    unsafe { env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?) };

    let proto_files: Vec<PathBuf> = std::fs::read_dir(&proto_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "proto"))
        .collect();

    let mut config = prost_build::Config::new();
    let fds = config.load_fds(&proto_files, &[&proto_dir])?;
    generate_data_type_id_table(&fds, &proto_dir, &out_dir)?;
    config.compile_fds(fds)?;

    println!("cargo:rerun-if-changed={}", proto_dir.display());
    Ok(())
}

/// Emit the mapping from EntitySpecifics oneof variant -> Chromium data type
/// id. Identical logic to sync-server/build.rs.
fn generate_data_type_id_table(
    fds: &FileDescriptorSet,
    proto_dir: &Path,
    out_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut variants: Vec<(String, i32)> = Vec::new();

    'outer: for file in &fds.file {
        for msg in &file.message_type {
            if msg.name() != "EntitySpecifics" {
                continue;
            }
            let Some(oneof_idx) = msg
                .oneof_decl
                .iter()
                .position(|o| o.name() == "specifics_variant")
            else {
                continue;
            };
            let oneof_idx = oneof_idx as i32;
            for field in &msg.field {
                if field.oneof_index == Some(oneof_idx) {
                    variants.push((field.name().to_upper_camel_case(), field.number()));
                }
            }
            break 'outer;
        }
    }

    if variants.is_empty() {
        return Err("EntitySpecifics.specifics_variant oneof not found".into());
    }

    let mut out = String::from("// @generated from build.rs — do not edit.\n\n");
    out.push_str("pub fn extract_data_type_id(entry: &sync_pb::SyncEntity) -> i32 {\n");
    out.push_str("    use sync_pb::entity_specifics::SpecificsVariant;\n");
    out.push_str("    let Some(specifics) = entry.specifics.as_ref() else { return 0; };\n");
    out.push_str("    let Some(variant) = specifics.specifics_variant.as_ref() else { return 0; };\n");
    out.push_str("    match variant {\n");
    for (name, tag) in &variants {
        out.push_str(&format!("        SpecificsVariant::{name}(_) => {tag},\n"));
    }
    out.push_str("    }\n}\n");

    std::fs::write(out_dir.join("data_type_id.rs"), out)?;
    println!("cargo:rerun-if-changed={}", proto_dir.display());
    Ok(())
}
