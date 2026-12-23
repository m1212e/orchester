/// A machine that asked to join with the claims of its image and waits for
/// an admin (D19.3): not a member.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingEntry {
    pub node_id: [u8; 32],
    /// The name the image was written for.
    pub name: String,
    /// The enrolment key of the image.
    pub enrol_key: [u8; 32],
    /// When it first asked, in seconds since the Unix epoch.
    pub since: u64,
    /// When its claims expire, in seconds since the Unix epoch.
    pub expires_at: u64,
    /// Another node id showed the same enrolment key: someone copied the
    /// image, so nobody can tell which machine is the right one.
    pub conflict: bool,
    /// The signed claims and the proof of the enrolment key, so the admin's
    /// machine need not take the node's word for `node_id`.
    pub statement: Vec<u8>,
    pub proof: Vec<u8>,
}
