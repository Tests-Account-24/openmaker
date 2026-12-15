//! Optional authenticated-file security metadata (session-identity.md 1-3).
//!
//! Request the account's reference leaf directly: downloading its parent
//! could also return authentication material. No security download enters
//! the schema/page caches or diagnostics. Zeroizing guards cover malformed,
//! refused and successful replies, including unexpected slot streams.

use om_data::host::{security, Privileges};
use om_data::CloseRequests;
#[cfg(test)]
use om_data::DataError;
use om_hbam::KeyTree;
use om_protocol::{DownloadReply, NodeState};
use om_session::Session;
use zeroize::{Zeroize, Zeroizing};

use crate::{download_tree, validate_download, Download};

#[derive(Default)]
pub(crate) struct CatalogPrivileges {
    pub principal: Option<Principal>,
    pub account: Option<Privileges>,
    pub access: Option<security::SetAccess>,
    pub full_access: Option<Privileges>,
}

/// Opaque identities from this Login and its own account's assigned-set leaf.
/// Names and another account's catalog entries cannot substitute for these.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Principal {
    account: Vec<u8>,
    set: Vec<u8>,
}

impl Principal {
    pub(crate) fn is_full_access(&self) -> bool {
        self.set == [1]
    }
}

pub(crate) fn account_key(result_key: &[u8]) -> Option<&[u8]> {
    security::account_key(result_key)
}

/// First stage of a pipelined security metadata read: the account's assigned
/// privilege-set key (if readable) and the extended-privileges node.
pub(crate) struct Stage1 {
    account: Vec<u8>,
    reference: Option<Vec<u8>>,
    extended: Option<PrivateDownload>,
}

impl Stage1 {
    /// Privilege-set keys (`[23, 2, 5, key]`) needed to finish decoding.
    pub(crate) fn set_keys(&self) -> Vec<Vec<u8>> {
        let mut keys = Vec::with_capacity(2);
        if let Some(reference) = &self.reference {
            keys.push(reference.clone());
        }
        if self.reference.as_deref() != Some(&[1]) {
            keys.push(vec![1]);
        }
        keys
    }
}

/// Decode and immediately zeroize stage-1 replies (`[23, 1, 5, account, 0x0b]`
/// and `[23, 3, 5]`).
pub(crate) fn decode_stage1(
    account: &[u8],
    reference_reply: Option<DownloadReply>,
    extended_reply: Option<DownloadReply>,
) -> Stage1 {
    let reference = reference_reply.and_then(|mut reply| account_reference(&mut reply));
    let extended =
        extended_reply.and_then(|reply| private_node_from_reply(&[&[23], &[3], &[5]], reply));
    Stage1 {
        account: account.to_vec(),
        reference,
        extended,
    }
}

/// Decode and immediately zeroize stage-2 privilege-set replies
/// (`[23, 2, 5, key]`). Every reply is guarded before any early exit.
pub(crate) fn finish_stage2(
    stage1: Stage1,
    set_replies: Vec<(Vec<u8>, Option<DownloadReply>)>,
) -> CatalogPrivileges {
    let guarded: Vec<(Vec<u8>, Option<PrivateDownload>)> = set_replies
        .into_iter()
        .map(|(key, reply)| {
            let data = reply.and_then(|reply| {
                let path = [&[23][..], &[2], &[5], key.as_slice()];
                private_node_from_reply(&path, reply)
            });
            (key, data)
        })
        .collect();
    let extended_path = [&[23][..], &[3], &[5]];
    let tree: Option<KeyTree<'_>> = stage1
        .extended
        .as_ref()
        .and_then(|data| download_tree(std::slice::from_ref(&data.0)).ok());
    let members = tree.as_ref().and_then(|t| t.node(&extended_path));
    let decode_set = |key: &[u8]| -> Option<(Privileges, Option<security::SetAccess>)> {
        let data = guarded
            .iter()
            .find(|(k, _)| k.as_slice() == key)?
            .1
            .as_ref()?;
        let path = [&[23][..], &[2], &[5], key];
        let tree = download_tree(std::slice::from_ref(&data.0)).ok()?;
        let set = tree.node(&path)?;
        Some((
            security::privilege_set(set, members)?,
            security::set_access(set).ok(),
        ))
    };
    let principal = stage1.reference.as_ref().map(|set| Principal {
        account: stage1.account.clone(),
        set: set.clone(),
    });
    let (account, access) = stage1
        .reference
        .as_deref()
        .and_then(decode_set)
        .map(|(account, access)| (Some(account), access))
        .unwrap_or_default();
    // Built-in set key 1 is [Full Access] (session-identity.md 2).
    // A missing or differently named member does not become that set.
    let full_access = if stage1.reference.as_deref() == Some(&[1]) {
        account.clone()
    } else {
        decode_set(&[1]).map(|(set, _)| set)
    }
    .filter(|set| set.account_set_name == "[Full Access]");
    CatalogPrivileges {
        principal,
        access,
        account,
        full_access,
    }
}

pub(crate) fn read_current_account(
    session: &mut Session,
    result_key: &[u8],
    cancel: &CloseRequests,
) -> CatalogPrivileges {
    use om_session::{BatchOp, BatchReply};
    let Some(account) = account_key(result_key) else {
        return CatalogPrivileges::default();
    };
    if cancel.pending() {
        return CatalogPrivileges::default();
    }
    let ref_path = [&[23][..], &[1], &[5], account, &[0x0b]];
    let ext_path = [&[23][..], &[3], &[5]];
    let unwrap_download = |item: Result<BatchReply, _>| match item.ok()? {
        BatchReply::Download(reply) => Some(reply),
        _ => None,
    };
    let stage1 = if session.supports_pipelining() {
        let stage1_ops = [
            BatchOp::Download {
                handle: 0,
                key_path: &ref_path,
            },
            BatchOp::Download {
                handle: 0,
                key_path: &ext_path,
            },
        ];
        match Session::execute_batch(&mut [session], &stage1_ops) {
            Ok(replies) => {
                let mut iter = replies.into_iter().map(unwrap_download);
                let reference = iter.next().flatten();
                let ext = iter.next().flatten();
                decode_stage1(account, reference, ext)
            }
            Err(_) => return CatalogPrivileges::default(),
        }
    } else {
        let reference = session.download(&ref_path).ok();
        if cancel.pending() {
            return CatalogPrivileges::default();
        }
        let ext = session.download(&ext_path).ok();
        decode_stage1(account, reference, ext)
    };
    if cancel.pending() {
        return CatalogPrivileges::default();
    }
    let set_keys = stage1.set_keys();
    let replies = if session.supports_pipelining() {
        let paths: Vec<[&[u8]; 4]> = set_keys
            .iter()
            .map(|key| [&[23][..], &[2], &[5], key.as_slice()])
            .collect();
        let ops: Vec<BatchOp<'_>> = paths
            .iter()
            .map(|p| BatchOp::Download {
                handle: 0,
                key_path: p.as_slice(),
            })
            .collect();
        match Session::execute_batch(&mut [session], &ops) {
            Ok(replies) => set_keys
                .into_iter()
                .zip(replies.into_iter().map(unwrap_download))
                .collect(),
            Err(_) => set_keys.into_iter().map(|key| (key, None)).collect(),
        }
    } else {
        let mut out = Vec::with_capacity(set_keys.len());
        for key in set_keys {
            if cancel.pending() {
                out.push((key, None));
                continue;
            }
            let reply = session
                .download(&[&[23][..], &[2], &[5], key.as_slice()])
                .ok();
            out.push((key, reply));
        }
        out
    };
    finish_stage2(stage1, replies)
}

/// Keep a node's borrowed decode inside the zeroizing download's lifetime.
struct PrivateDownload(Download);

impl Drop for PrivateDownload {
    fn drop(&mut self) {
        self.0.slots.zeroize();
    }
}

#[cfg(test)]
type Fetch<'a> = dyn FnMut(&[&[u8]]) -> Result<DownloadReply, DataError> + 'a;

fn private_node_from_reply(path: &[&[u8]], mut reply: DownloadReply) -> Option<PrivateDownload> {
    let value = Zeroizing::new(std::mem::take(&mut reply.value));
    let data = PrivateDownload(Download {
        path: path.iter().map(|s| s.to_vec()).collect(),
        slots: std::mem::take(&mut reply.slots),
    });
    if reply.lock_error != 0 || reply.node_state != NodeState::NonTerminal || !value.is_empty() {
        return None;
    }
    validate_download(&data.0).ok()?;
    Some(data)
}

/// Erase a reply in place, so even unexpected node data has a guarded
/// lifetime. Retaining the slices' lengths also lets tests inspect erasure.
struct AccountReply<'a>(&'a mut DownloadReply);

impl Drop for AccountReply<'_> {
    fn drop(&mut self) {
        self.0.value.as_mut_slice().zeroize();
        self.0.slots.as_mut_slice().zeroize();
    }
}

/// Extract just the framed set key and erase every returned byte before
/// releasing the reply, on success, refusal and malformed data alike.
fn account_reference(reply: &mut DownloadReply) -> Option<Vec<u8>> {
    let reply = AccountReply(reply);
    (reply.0.lock_error == 0
        && reply.0.node_state == NodeState::Terminal
        && reply.0.slots.is_empty())
    .then(|| security::account_key(&reply.0.value).map(<[u8]>::to_vec))
    .flatten()
}

#[cfg(test)]
fn read_with(result_key: &[u8], fetch: &mut Fetch<'_>) -> CatalogPrivileges {
    let Some(account) = account_key(result_key) else {
        return CatalogPrivileges::default();
    };
    let ref_reply = fetch(&[&[23], &[1], &[5], account, &[0x0b]]).ok();
    let ext_reply = fetch(&[&[23], &[3], &[5]]).ok();
    let stage1 = decode_stage1(account, ref_reply, ext_reply);
    let set_replies = stage1
        .set_keys()
        .into_iter()
        .map(|key| {
            let reply = fetch(&[&[23], &[2], &[5], key.as_slice()]).ok();
            (key, reply)
        })
        .collect();
    finish_stage2(stage1, set_replies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_hbam::slot::{encode_chunk, minimal_code, BEGIN, POP};
    use om_protocol::Resume;

    fn set_reply() -> DownloadReply {
        let name = om_scsu::encode_scsu("Office");
        let mut slots = vec![BEGIN];
        slots.extend(
            encode_chunk(
                minimal_code(false, 1, Some(name.len())).unwrap(),
                &[0x10],
                &name,
            )
            .unwrap(),
        );
        slots.push(POP);
        DownloadReply::node(slots, Resume::complete())
    }

    #[test]
    fn account_reply_buffers_are_erased_on_success_refusal_and_malformed_nodes() {
        let mut reply = DownloadReply::terminal(vec![2, 0x80, 0x84]);
        assert_eq!(account_reference(&mut reply), Some(vec![0x80, 0x84]));
        assert_eq!(reply.value, [0, 0, 0]);
        for (state, lock_error) in [
            (NodeState::NonTerminal, 0),
            (NodeState::Terminal, 9),
            (NodeState::Terminal, 0),
        ] {
            let mut reply = DownloadReply::terminal(b"synthetic-authentication-material".to_vec());
            reply.slots = b"unexpected-sensitive-node-data".to_vec();
            reply.node_state = state;
            reply.lock_error = lock_error;
            assert!(account_reference(&mut reply).is_none());
            assert!(reply.value.iter().all(|byte| *byte == 0));
            assert!(reply.slots.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn sensitive_account_parents_are_never_requested_and_optional_failures_keep_known_names() {
        let mut paths = Vec::new();
        let mut fetch = |path: &[&[u8]]| {
            paths.push(path.iter().map(|s| s.to_vec()).collect::<Vec<_>>());
            match path {
                [a, b, c, account, leaf]
                    if *a == [23]
                        && *b == [1]
                        && *c == [5]
                        && *account == [0x80, 0x81]
                        && *leaf == [0x0b] =>
                {
                    Ok(DownloadReply::terminal(vec![2, 0x80, 0x84]))
                }
                [a, b, c, set] if *a == [23] && *b == [2] && *c == [5] && *set == [0x80, 0x84] => {
                    Ok(set_reply())
                }
                _ => Err(DataError::new("refused optional metadata")),
            }
        };
        let got = read_with(&[2, 0x80, 0x81], &mut fetch);
        let account = got.account.unwrap();
        assert_eq!(account.account_set_name, "Office");
        assert_eq!(account.record_access, None);
        assert!(account.extended.is_empty());
        assert!(got.full_access.is_none());
        assert!(paths
            .iter()
            .filter(|p| p.get(1) == Some(&vec![1]))
            .all(|p| p.len() == 5 && p.last() == Some(&vec![0x0b])));

        for reference in [vec![1, 3, 4], vec![], vec![0]] {
            let got = read_with(&[2, 0x80, 0x81], &mut |path| {
                if path.len() == 5 {
                    Ok(DownloadReply::terminal(reference.clone()))
                } else {
                    Err(DataError::new("refused"))
                }
            });
            assert!(got.account.is_none());
        }
        let got = read_with(&[1, 3], &mut |_| Err(DataError::new("refused")));
        assert!(got.account.is_none());
    }
}
