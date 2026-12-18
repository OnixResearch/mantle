//! Nix-standard `.ls` NAR directory listing JSON generator.
//!
//! Produces version-1 Nix binary cache listing documents:
//! ```json
//! {
//!   "version": 1,
//!   "root": {
//!     "type": "directory",
//!     "entries": {
//!       "bin": {
//!         "type": "directory",
//!         "entries": {
//!           "hello": {
//!             "type": "regular",
//!             "size": 12,
//!             "executable": true,
//!             "narOffset": 288
//!           }
//!         }
//!       }
//!     }
//!   }
//! }
//! ```
//!
//! `narOffset` values are exact byte offsets into the uncompressed NAR stream
//! where each regular file's raw contents begin, matching Nix's `nar-archive-1`
//! wire layout without requiring file blob reads.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::Node;
use snix_castore::directoryservice::DirectoryService;

use crate::Error;
use crate::handle::StoreHandle;

/// NAR v1 fixed wire token byte lengths (8-byte padded little-endian strings):
/// `"nix-archive-1" "(" "type"` = (8+16) + (8+8) + (8+8) = 56 bytes.
const NAR_TOK_HEADER_LEN: u64 = 56;
/// `"symlink" "target"` = (8+8) + (8+8) = 32 bytes.
const NAR_TOK_SYM_LEN: u64 = 32;
/// `"regular" "contents"` = (8+8) + (8+8) = 32 bytes.
const NAR_TOK_REG_LEN: u64 = 32;
/// `"regular" "executable" "" "contents"` = (8+8) + (8+16) + (8+0) + (8+8) = 64 bytes.
const NAR_TOK_EXE_LEN: u64 = 64;
/// `"directory"` = (8+16) = 24 bytes.
const NAR_TOK_DIR_LEN: u64 = 24;
/// `"entry" "(" "name"` = (8+8) + (8+8) + (8+8) = 48 bytes.
const NAR_TOK_ENT_LEN: u64 = 48;
/// `"node" "(" "type"` = (8+8) + (8+8) + (8+8) = 48 bytes.
const NAR_TOK_NOD_LEN: u64 = 48;
/// `")"` = (8+8) = 16 bytes.
const NAR_TOK_PAR_LEN: u64 = 16;

/// Nix binary cache `.ls` JSON schema version.
pub const NAR_LISTING_VERSION: u32 = 1;

/// Maximum directory recursion depth permitted when building a NAR listing.
pub const MAX_NAR_LISTING_DEPTH: usize = 256;

/// Maximum total castore nodes visited when building a NAR listing.
pub const MAX_NAR_LISTING_NODES: usize = 1_000_000;

/// Root Nix `.ls` NAR listing document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarListing {
    pub version: u32,
    pub root: NarListingNode,
}

/// A single node inside a Nix `.ls` NAR listing tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum NarListingNode {
    Directory {
        entries: BTreeMap<String, NarListingNode>,
    },
    Regular {
        size: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        executable: bool,
        #[serde(default, rename = "narOffset")]
        nar_offset: u64,
    },
    Symlink {
        target: String,
    },
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl NarListing {
    /// Serialize the listing to compact Nix-standard JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(self).map_err(|e| Error::Export(format!("serializing NAR listing JSON: {e}")))
    }

    /// Serialize the listing to a compact Nix-standard JSON string.
    pub fn to_json_string(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(|e| Error::Export(format!("serializing NAR listing JSON: {e}")))
    }

    /// Parse and validate a Nix `.ls` JSON listing document.
    pub fn from_json_str(input: &str) -> Result<Self, Error> {
        let listing: Self =
            serde_json::from_str(input).map_err(|e| Error::Cache(format!("parsing NAR listing JSON: {e}")))?;
        if listing.version != NAR_LISTING_VERSION {
            return Err(Error::Cache(format!(
                "unsupported NAR listing version {}, expected {NAR_LISTING_VERSION}",
                listing.version
            )));
        }
        Ok(listing)
    }
}

/// Compute the `<32-char-nixbase32-hash>.ls` filename for a store path.
pub fn nar_listing_filename_for<S: AsRef<str>>(store_path: &StorePath<S>) -> String {
    let digest_str = nixbase32::encode(store_path.digest());
    format!("{digest_str}.ls")
}

/// Build a Nix-standard `.ls` NAR listing directly from a `StoreHandle` and root castore `Node`.
pub async fn build_nar_listing(handle: &StoreHandle, root: &Node) -> Result<NarListing, Error> {
    let directory_service = handle.directory_service();
    let (listing, _nar_size) = build_nar_listing_with_size(root, directory_service.as_ref()).await?;
    Ok(listing)
}

/// Build a Nix-standard `.ls` NAR listing along with the exact computed uncompressed NAR byte length.
pub async fn build_nar_listing_with_size(
    root: &Node,
    directory_service: &dyn DirectoryService,
) -> Result<(NarListing, u64), Error> {
    let mut state = WalkState {
        offset: NAR_TOK_HEADER_LEN,
        visited_nodes: 0,
    };
    let root_node = walk_castore_node(root, directory_service, 0, &mut state).await?;
    Ok((
        NarListing {
            version: NAR_LISTING_VERSION,
            root: root_node,
        },
        state.offset,
    ))
}

struct WalkState {
    offset: u64,
    visited_nodes: usize,
}

impl WalkState {
    fn advance(&mut self, bytes: u64) -> Result<(), Error> {
        self.offset = self
            .offset
            .checked_add(bytes)
            .ok_or_else(|| Error::Export("NAR byte offset overflow while building listing".to_string()))?;
        Ok(())
    }

    fn advance_padded_bytes(&mut self, len: u64) -> Result<(), Error> {
        let padded = padded_nar_len(len)?;
        self.advance(8)?;
        self.advance(padded)
    }

    fn count_node(&mut self) -> Result<(), Error> {
        self.visited_nodes = self.visited_nodes.saturating_add(1);
        if self.visited_nodes > MAX_NAR_LISTING_NODES {
            return Err(Error::Export(format!("NAR listing exceeds maximum node bound of {MAX_NAR_LISTING_NODES}")));
        }
        Ok(())
    }
}

fn padded_nar_len(len: u64) -> Result<u64, Error> {
    let rem = len & 7;
    let pad = if rem == 0 { 0 } else { 8 - rem };
    len.checked_add(pad).ok_or_else(|| Error::Export("NAR padded length overflow".to_string()))
}

fn walk_castore_node<'a>(
    node: &'a Node,
    directory_service: &'a dyn DirectoryService,
    depth: usize,
    state: &'a mut WalkState,
) -> Pin<Box<dyn Future<Output = Result<NarListingNode, Error>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_NAR_LISTING_DEPTH {
            return Err(Error::Export(format!(
                "NAR listing exceeds maximum directory depth of {MAX_NAR_LISTING_DEPTH}"
            )));
        }
        state.count_node()?;

        match node {
            Node::File { size, executable, .. } => {
                let tok_len = if *executable { NAR_TOK_EXE_LEN } else { NAR_TOK_REG_LEN };
                state.advance(tok_len)?;
                // 8-byte little-endian content length precedes raw file contents.
                state.advance(8)?;
                let nar_offset = state.offset;
                let padded_contents = padded_nar_len(*size)?;
                state.advance(padded_contents)?;
                state.advance(NAR_TOK_PAR_LEN)?;

                Ok(NarListingNode::Regular {
                    size: *size,
                    executable: *executable,
                    nar_offset,
                })
            }
            Node::Symlink { target } => {
                let target_bytes: &[u8] = target.as_ref();
                let target_str = std::str::from_utf8(target_bytes)
                    .map_err(|e| Error::Export(format!("symlink target is not valid UTF-8 for .ls JSON: {e}")))?;
                state.advance(NAR_TOK_SYM_LEN)?;
                state.advance_padded_bytes(target_bytes.len() as u64)?;
                state.advance(NAR_TOK_PAR_LEN)?;

                Ok(NarListingNode::Symlink {
                    target: target_str.to_string(),
                })
            }
            Node::Directory { digest, .. } => {
                let directory = directory_service
                    .get(digest)
                    .await
                    .map_err(|e| Error::DirectoryService(format!("fetching directory {digest} for NAR listing: {e}")))?
                    .ok_or_else(|| Error::DirectoryService(format!("directory {digest} missing for NAR listing")))?;

                state.advance(NAR_TOK_DIR_LEN)?;

                let mut entries = BTreeMap::new();
                let mut entry_count: usize = 0;

                for (name, child_node) in directory.nodes() {
                    if entry_count > 0 {
                        state.advance(NAR_TOK_PAR_LEN)?;
                    }
                    let name_bytes: &[u8] = name.as_ref();
                    let name_str = std::str::from_utf8(name_bytes).map_err(|e| {
                        Error::Export(format!("directory entry name is not valid UTF-8 for .ls JSON: {e}"))
                    })?;

                    state.advance(NAR_TOK_ENT_LEN)?;
                    state.advance_padded_bytes(name_bytes.len() as u64)?;
                    state.advance(NAR_TOK_NOD_LEN)?;

                    let child_listing = walk_castore_node(child_node, directory_service, depth + 1, state).await?;
                    entries.insert(name_str.to_string(), child_listing);
                    entry_count += 1;
                }

                if entry_count > 0 {
                    state.advance(NAR_TOK_PAR_LEN)?;
                }
                state.advance(NAR_TOK_PAR_LEN)?;

                Ok(NarListingNode::Directory { entries })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;

    async fn open_test_store(dir: &std::path::Path) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    async fn ingest_blob(handle: &StoreHandle, bytes: &[u8]) -> snix_castore::B3Digest {
        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(bytes).await.unwrap();
        writer.close().await.unwrap()
    }

    async fn render_nar_bytes(handle: &StoreHandle, node: &Node) -> Vec<u8> {
        let mut buf = Vec::new();
        handle.render_nar(node, &mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn listing_regular_and_executable_root_files_match_exact_nar_offsets() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;

        let regular_bytes = b"hello world";
        let reg_digest = ingest_blob(&handle, regular_bytes).await;
        let reg_node = Node::File {
            digest: reg_digest,
            size: regular_bytes.len() as u64,
            executable: false,
        };
        let reg_nar = render_nar_bytes(&handle, &reg_node).await;
        let (reg_listing, reg_computed_size) =
            build_nar_listing_with_size(&reg_node, handle.directory_service().as_ref()).await.unwrap();

        assert_eq!(reg_listing.version, 1);
        assert_eq!(reg_computed_size, reg_nar.len() as u64);
        match &reg_listing.root {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert_eq!(*size, regular_bytes.len() as u64);
                assert!(!executable);
                assert_eq!(&reg_nar[*nar_offset as usize..(*nar_offset + *size) as usize], regular_bytes);
            }
            other => panic!("expected Regular node, got {other:?}"),
        }
        // Regular non-executable JSON must omit "executable" field.
        let reg_json = reg_listing.to_json_string().unwrap();
        assert!(!reg_json.contains("\"executable\""), "unexpected executable field in {reg_json}");
        assert!(reg_json.contains("\"narOffset\""));

        let exe_bytes = b"#!/bin/sh\necho hi\n";
        let exe_digest = ingest_blob(&handle, exe_bytes).await;
        let exe_node = Node::File {
            digest: exe_digest,
            size: exe_bytes.len() as u64,
            executable: true,
        };
        let exe_nar = render_nar_bytes(&handle, &exe_node).await;
        let (exe_listing, exe_computed_size) =
            build_nar_listing_with_size(&exe_node, handle.directory_service().as_ref()).await.unwrap();
        assert_eq!(exe_computed_size, exe_nar.len() as u64);
        match &exe_listing.root {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert_eq!(*size, exe_bytes.len() as u64);
                assert!(*executable);
                assert_eq!(&exe_nar[*nar_offset as usize..(*nar_offset + *size) as usize], exe_bytes);
            }
            other => panic!("expected Regular node, got {other:?}"),
        }
        let exe_json = exe_listing.to_json_string().unwrap();
        assert!(exe_json.contains("\"executable\":true"), "missing executable:true in {exe_json}");
    }

    #[tokio::test]
    async fn listing_nested_directory_tree_matches_exact_nar_offsets_and_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;

        let bin_content = b"#!/bin/sh\nexit 0\n"; // 17 bytes (unaligned)
        let empty_content = b""; // 0 bytes
        let aligned_content = b"12345678abcdefgh"; // 16 bytes (8-byte aligned)
        let readme_content = b"Mantle NAR listing test\n"; // 24 bytes

        let bin_digest = ingest_blob(&handle, bin_content).await;
        let empty_digest = ingest_blob(&handle, empty_content).await;
        let aligned_digest = ingest_blob(&handle, aligned_content).await;
        let readme_digest = ingest_blob(&handle, readme_content).await;

        // Build nested directories:
        // /
        //   README.md (regular)
        //   bin/
        //     app (executable)
        //     link -> ./app (symlink)
        //   empty/ (empty directory)
        //   lib/
        //     aligned.dat (regular, 16 bytes)
        //     zero.dat (regular, 0 bytes)
        let bin_dir = Directory::try_from_iter([
            (
                PathComponent::try_from("app").unwrap(),
                Node::File {
                    digest: bin_digest,
                    size: bin_content.len() as u64,
                    executable: true,
                },
            ),
            (
                PathComponent::try_from("link").unwrap(),
                Node::Symlink {
                    target: "./app".try_into().unwrap(),
                },
            ),
        ])
        .unwrap();
        let bin_dir_size = bin_dir.size();
        let bin_dir_digest = handle.directory_service().put(bin_dir).await.unwrap();

        let empty_dir = Directory::new();
        let empty_dir_size = empty_dir.size();
        let empty_dir_digest = handle.directory_service().put(empty_dir).await.unwrap();

        let lib_dir = Directory::try_from_iter([
            (
                PathComponent::try_from("aligned.dat").unwrap(),
                Node::File {
                    digest: aligned_digest,
                    size: aligned_content.len() as u64,
                    executable: false,
                },
            ),
            (
                PathComponent::try_from("zero.dat").unwrap(),
                Node::File {
                    digest: empty_digest,
                    size: 0,
                    executable: false,
                },
            ),
        ])
        .unwrap();
        let lib_dir_size = lib_dir.size();
        let lib_dir_digest = handle.directory_service().put(lib_dir).await.unwrap();

        let root_dir = Directory::try_from_iter([
            (
                PathComponent::try_from("README.md").unwrap(),
                Node::File {
                    digest: readme_digest,
                    size: readme_content.len() as u64,
                    executable: false,
                },
            ),
            (
                PathComponent::try_from("bin").unwrap(),
                Node::Directory {
                    digest: bin_dir_digest,
                    size: bin_dir_size,
                },
            ),
            (
                PathComponent::try_from("empty").unwrap(),
                Node::Directory {
                    digest: empty_dir_digest,
                    size: empty_dir_size,
                },
            ),
            (
                PathComponent::try_from("lib").unwrap(),
                Node::Directory {
                    digest: lib_dir_digest,
                    size: lib_dir_size,
                },
            ),
        ])
        .unwrap();
        let root_dir_size = root_dir.size();
        let root_dir_digest = handle.directory_service().put(root_dir).await.unwrap();
        let root_node = Node::Directory {
            digest: root_dir_digest,
            size: root_dir_size,
        };

        let nar_bytes = render_nar_bytes(&handle, &root_node).await;
        let (listing, computed_nar_size) =
            build_nar_listing_with_size(&root_node, handle.directory_service().as_ref()).await.unwrap();

        assert_eq!(computed_nar_size, nar_bytes.len() as u64, "computed NAR byte size must match rendered NAR");

        // JSON round-trip check.
        let json = listing.to_json_string().unwrap();
        let reparsed = NarListing::from_json_str(&json).unwrap();
        assert_eq!(listing, reparsed);

        let NarListingNode::Directory { entries } = &reparsed.root else {
            panic!("root must be directory");
        };

        // Check README.md
        match entries.get("README.md").unwrap() {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert!(!executable);
                assert_eq!(&nar_bytes[*nar_offset as usize..(*nar_offset + *size) as usize], readme_content);
            }
            other => panic!("expected regular README.md, got {other:?}"),
        }

        // Check bin/app & bin/link
        let NarListingNode::Directory { entries: bin_entries } = entries.get("bin").unwrap() else {
            panic!("bin must be directory");
        };
        match bin_entries.get("app").unwrap() {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert!(*executable);
                assert_eq!(&nar_bytes[*nar_offset as usize..(*nar_offset + *size) as usize], bin_content);
            }
            other => panic!("expected executable bin/app, got {other:?}"),
        }
        match bin_entries.get("link").unwrap() {
            NarListingNode::Symlink { target } => assert_eq!(target, "./app"),
            other => panic!("expected symlink bin/link, got {other:?}"),
        }

        // Check empty/
        let NarListingNode::Directory { entries: empty_entries } = entries.get("empty").unwrap() else {
            panic!("empty must be directory");
        };
        assert!(empty_entries.is_empty());

        // Check lib/aligned.dat and lib/zero.dat
        let NarListingNode::Directory { entries: lib_entries } = entries.get("lib").unwrap() else {
            panic!("lib must be directory");
        };
        match lib_entries.get("aligned.dat").unwrap() {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert!(!executable);
                assert_eq!(&nar_bytes[*nar_offset as usize..(*nar_offset + *size) as usize], aligned_content);
            }
            other => panic!("expected regular lib/aligned.dat, got {other:?}"),
        }
        match lib_entries.get("zero.dat").unwrap() {
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            } => {
                assert!(!executable);
                assert_eq!(*size, 0);
                assert_eq!(&nar_bytes[*nar_offset as usize..(*nar_offset + *size) as usize], empty_content);
            }
            other => panic!("expected regular lib/zero.dat, got {other:?}"),
        }
    }

    #[test]
    fn from_json_rejects_unknown_version() {
        let bad = r#"{"version":2,"root":{"type":"symlink","target":"x"}}"#;
        let err = NarListing::from_json_str(bad).unwrap_err();
        assert!(err.to_string().contains("unsupported NAR listing version"));
    }

    #[test]
    fn from_json_roundtrips_with_and_without_nar_offset() {
        // With explicit narOffset
        let with_offset = r#"{"version":1,"root":{"type":"directory","entries":{"a":{"type":"regular","size":42,"executable":true,"narOffset":288},"b":{"type":"regular","size":7,"narOffset":512}}}}"#;
        let parsed_with = NarListing::from_json_str(with_offset).expect("must parse .ls with narOffset");
        let reserialized = parsed_with.to_json_string().unwrap();
        let reparsed = NarListing::from_json_str(&reserialized).unwrap();
        assert_eq!(parsed_with, reparsed);
        let NarListingNode::Directory { entries } = &reparsed.root else {
            panic!("expected root directory");
        };
        assert_eq!(
            entries.get("a"),
            Some(&NarListingNode::Regular {
                size: 42,
                executable: true,
                nar_offset: 288,
            })
        );
        assert_eq!(
            entries.get("b"),
            Some(&NarListingNode::Regular {
                size: 7,
                executable: false,
                nar_offset: 512,
            })
        );

        // Without narOffset (legacy / Harmonia-minimal .ls JSON)
        let without_offset = r#"{"version":1,"root":{"type":"directory","entries":{"README":{"type":"regular","size":19},"run":{"type":"regular","size":10,"executable":true}}}}"#;
        let parsed_without = NarListing::from_json_str(without_offset).expect("must parse .ls without narOffset");
        let NarListingNode::Directory { entries: entries_no_off } = &parsed_without.root else {
            panic!("expected root directory");
        };
        assert_eq!(
            entries_no_off.get("README"),
            Some(&NarListingNode::Regular {
                size: 19,
                executable: false,
                nar_offset: 0,
            })
        );
        assert_eq!(
            entries_no_off.get("run"),
            Some(&NarListingNode::Regular {
                size: 10,
                executable: true,
                nar_offset: 0,
            })
        );
        // Round-trip reserialization succeeds cleanly.
        let roundtrip_without = NarListing::from_json_str(&parsed_without.to_json_string().unwrap()).unwrap();
        assert_eq!(parsed_without, roundtrip_without);
    }

    #[tokio::test]
    async fn listing_root_symlink_matches_rendered_nar_size() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let sym_node = Node::Symlink {
            target: "/nix/store/target-bin".try_into().unwrap(),
        };
        let nar = render_nar_bytes(&handle, &sym_node).await;
        let (listing, computed_size) =
            build_nar_listing_with_size(&sym_node, handle.directory_service().as_ref()).await.unwrap();
        assert_eq!(computed_size, nar.len() as u64);
        assert_eq!(
            listing.root,
            NarListingNode::Symlink {
                target: "/nix/store/target-bin".to_string()
            }
        );
    }
}
