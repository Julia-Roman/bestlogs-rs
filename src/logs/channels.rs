use serde::{Serialize, Serializer};

use super::Channel;

/// An instance's `/channels` list, arranged so a membership test is a binary
/// search instead of a scan.
///
/// `get_instance` probes every alive instance on every lookup, and the lists
/// are enormous, so an O(n) membership test costs a string comparison per
/// listed channel on every request.
///
/// `channels` is held sorted by login, for resolving a channel a request
/// names by login; `by_id` orders it by id, which is what membership is
/// tested by, at 4 bytes per channel.
pub struct InstanceChannels {
    channels: Vec<Channel>,
    by_id: Vec<u32>,
}

impl InstanceChannels {
    pub fn new(mut channels: Vec<Channel>) -> InstanceChannels {
        // `u32` indices cap this at 4B channels per instance; the truncation
        // guard keeps a nonsensical upstream response from silently aliasing
        // index 0 rather than just being ignored.
        let len = channels.len().min(u32::MAX as usize);
        channels.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut by_id: Vec<u32> = (0..len as u32).collect();
        by_id.sort_unstable_by(|&a, &b| {
            channels[a as usize]
                .user_id
                .cmp(&channels[b as usize].user_id)
        });
        InstanceChannels { channels, by_id }
    }

    pub fn empty() -> InstanceChannels {
        InstanceChannels {
            channels: Vec::new(),
            by_id: Vec::new(),
        }
    }

    pub fn contains_id(&self, id: &str) -> bool {
        self.by_id
            .binary_search_by(|&i| self.channels[i as usize].user_id.as_ref().cmp(id))
            .is_ok()
    }

    pub fn find_login(&self, login: &str) -> Option<&Channel> {
        self.channels
            .binary_search_by(|c| c.name.as_ref().cmp(login))
            .ok()
            .map(|i| &self.channels[i])
    }

    pub fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    pub fn len(&self) -> usize {
        self.channels.len()
    }
}

/// Serializes as the bare channel array, the same shape `/instances` returned
/// when this was a plain `Vec<Channel>` (in login order rather than the
/// instance's own; no client depends on the ordering).
impl Serialize for InstanceChannels {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.channels.serialize(serializer)
    }
}
