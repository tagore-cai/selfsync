//! Test helper: generate type-safe protobuf sync requests and decode responses.
//!
//! Usage:
//!   cargo run -p selfsync-server --bin gen_cases -- encode <outdir> <email>
//!   cargo run -p selfsync-server --bin gen_cases -- decode <response-file>
//!
//! It reuses the exact generated protobuf types from build.rs, so the wire
//! format matches what Chrome sends and what both servers expect.

use std::env;
use std::fs;
use std::path::PathBuf;

use prost::Message;

#[allow(clippy::all, dead_code, deprecated, unreachable_patterns)]
mod sync_pb {
    include!(concat!(env!("OUT_DIR"), "/sync_pb.rs"));
}

use sync_pb::client_to_server_message::Contents;
use sync_pb::sync_enums;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");

    match mode {
        "encode" => {
            let out = PathBuf::from(args.get(2).ok_or("encode: need outdir")?);
            let email = args
                .get(3)
                .cloned()
                .unwrap_or_else(|| "test@example.com".to_string());
            fs::create_dir_all(&out)?;

            // Case 1: first GET_UPDATES (NEW_CLIENT), Nigori + bookmarks markers,
            // need_encryption_key=true. This is what triggers user init.
            let gu = sync_pb::ClientToServerMessage {
                share: email.clone(),
                message_contents: Contents::GetUpdates as i32,
                get_updates: Some(sync_pb::GetUpdatesMessage {
                    from_progress_marker: vec![
                        marker(47745), // Nigori
                        marker(32904), // Bookmarks
                    ],
                    need_encryption_key: Some(true),
                    get_updates_origin: Some(sync_enums::GetUpdatesOrigin::NewClient as i32),
                    ..Default::default()
                }),
                store_birthday: None,
                ..Default::default()
            };
            fs::write(out.join("getupdates.bin"), gu.encode_to_vec())?;

            // Case 2: COMMIT one bookmark entity (version 0 = CREATE).
            let specifics = sync_pb::EntitySpecifics {
                specifics_variant: Some(sync_pb::entity_specifics::SpecificsVariant::Bookmark(
                    sync_pb::BookmarkSpecifics {
                        full_title: Some("Test bookmark".to_string()),
                        url: Some("https://example.com/".to_string()),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            };
            let entity = sync_pb::SyncEntity {
                id_string: Some("client-bookmark-1".to_string()),
                version: Some(0),
                name: Some("Test bookmark".to_string()),
                specifics: Some(specifics),
                folder: Some(false),
                deleted: Some(false),
                ..Default::default()
            };
            let commit = sync_pb::ClientToServerMessage {
                share: email.clone(),
                message_contents: Contents::Commit as i32,
                commit: Some(sync_pb::CommitMessage {
                    entries: vec![entity],
                    cache_guid: Some("test-cache-guid-1".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            fs::write(out.join("commit.bin"), commit.encode_to_vec())?;

            // Case 3: GET_UPDATES after commit (GU_TRIGGER), to fetch the bookmark.
            let gu2 = sync_pb::ClientToServerMessage {
                share: email,
                message_contents: Contents::GetUpdates as i32,
                get_updates: Some(sync_pb::GetUpdatesMessage {
                    from_progress_marker: vec![marker(32904)],
                    need_encryption_key: Some(false),
                    get_updates_origin: Some(sync_enums::GetUpdatesOrigin::Periodic as i32),
                    ..Default::default()
                }),
                ..Default::default()
            };
            fs::write(out.join("getupdates_after.bin"), gu2.encode_to_vec())?;

            println!("wrote 3 cases to {}", out.display());
        }
        "decode" => {
            let file = args.get(2).ok_or("decode: need response file")?;
            let bytes = fs::read(file)?;
            let resp = sync_pb::ClientToServerResponse::decode(bytes.as_slice())?;
            println!("error_code = {:?}", resp.error_code);
            println!("store_birthday = {:?}", resp.store_birthday);
            println!("client_command = {:?}", resp.client_command.is_some());
            println!("new_bag_of_chips = {:?}", resp.new_bag_of_chips.is_some());
            if let Some(gu) = resp.get_updates {
                println!("GET_UPDATES entries = {}", gu.entries.len());
                println!("  changes_remaining = {:?}", gu.changes_remaining);
                println!("  encryption_keys = {}", gu.encryption_keys.len());
                println!("  new_progress_markers = {}", gu.new_progress_marker.len());
                for e in &gu.entries {
                    let dtype = e
                        .specifics
                        .as_ref()
                        .and_then(|s| s.specifics_variant.as_ref())
                        .map(|v| format!("{v:?}"))
                        .unwrap_or_else(|| "none".to_string());
                    println!(
                        "  - id={:?} version={:?} folder={:?} specifics={}",
                        e.id_string, e.version, e.folder, dtype
                    );
                }
            }
            if let Some(c) = resp.commit {
                println!("COMMIT entry_responses = {}", c.entryresponse.len());
                for er in &c.entryresponse {
                    println!(
                        "  - id={:?} version={:?} response_type={:?}",
                        er.id_string, er.version, er.response_type
                    );
                }
            }
        }
        _ => {
            eprintln!("usage: gen_cases encode <outdir> [email] | decode <file>");
            std::process::exit(2);
        }
    }
    Ok(())
}

fn marker(data_type_id: i32) -> sync_pb::DataTypeProgressMarker {
    sync_pb::DataTypeProgressMarker {
        data_type_id: Some(data_type_id),
        ..Default::default()
    }
}
