//! Where the people in the photos are found: on this device, or on the sync server it is signed in to.
//!
//! Two devices finding the same people is hours of work done twice, so one of them does it (`faces.setPlace`). Until the
//! person chooses, it is the server when it finds this user's people (an administrator turned it on), else this device.
//! What the server said last is kept with the library: a server that doesn't answer (asleep, out of reach) hasn't stopped
//! being the one that does it, and this device waits for it instead of starting on the whole library itself. A server that
//! was never reached is waited for too.
//!
//! On this device it is the recognition scan (`faces.pump`) and the face finder of the indexing run (`vision.setFaces`).
//! What they found so far stays when the server takes over. The work a device does *for* the server (`vision.setHelper`) is
//! apart from this: those are the server's photos, counted by the server.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Session;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeoplePlace {
    Server,
    Device,
}

impl PeoplePlace {
    pub fn key(self) -> &'static str {
        match self {
            PeoplePlace::Server => "server",
            PeoplePlace::Device => "device",
        }
    }

    pub fn from_key(key: &str) -> Option<PeoplePlace> {
        [PeoplePlace::Server, PeoplePlace::Device].into_iter().find(|p| p.key() == key)
    }
}

/// What a server last said of finding this user's people.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ServerPeople {
    pub server: String,
    pub user: String,
    pub finds: bool,
}

impl Session {
    /// Whether the server this library is signed in to finds the user's people, as it said last (`None`: it never
    /// answered).
    pub fn server_finds_people(&self) -> Option<bool> {
        let c = &self.sync.as_ref()?.config;
        self.vision.server_people.as_ref().filter(|p| p.server == c.server && p.user == c.user).map(|p| p.finds)
    }

    /// Where the people in the photos are found (see the module).
    pub fn people_place(&self) -> PeoplePlace {
        if !self.vision_signed_in() {
            return PeoplePlace::Device;
        }
        match self.vision.people_place {
            Some(place) => place,
            // (this device was chosen to work alone, or to send the server what it finds)
            None if self.vision.local_only || self.vision.share_with_server => PeoplePlace::Device,
            None if self.server_finds_people() == Some(false) => PeoplePlace::Device,
            None => PeoplePlace::Server,
        }
    }

    /// Choose where people are found (`faces.setPlace`); `None`: as the server has it.
    pub fn set_people_place(&mut self, place: Option<PeoplePlace>) -> crate::Result<()> {
        self.vision.people_place = place;
        if self.people_place() == PeoplePlace::Device {
            // (choosing this device is asking for it to look)
            self.work_asked_for(crate::work::PEOPLE);
        }
        self.save_prefs()
    }

    /// The server's answer to the status question: kept when it is news.
    pub(crate) fn server_people_said(&mut self, server: &str, user: &str, finds: bool) {
        let said = ServerPeople { server: server.into(), user: user.into(), finds };
        if self.vision.server_people.as_ref() == Some(&said) {
            return;
        }
        self.vision.server_people = Some(said);
        if let Err(e) = self.save_prefs() {
            log::warn!("where people are found: {e}");
        }
    }

    /// Whether looking for people is switched on here at all: recognition, or the indexing run's face finder (`None`: not
    /// looked at yet).
    pub(crate) fn finds_people_here(&self) -> Option<bool> {
        if self.vision.faces {
            return Some(true);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.faces.enabled_seen.map(|(_, on)| on)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Some(false)
        }
    }

    /// The server is the one to find people and doesn't answer, while this device could have looked: a frontend says that
    /// it waits. Not when this device finds them for the server: that work has a row of its own, which says so.
    pub(crate) fn waits_for_the_servers_people(&self) -> bool {
        self.finds_people_here() == Some(true)
            && self.people_place() == PeoplePlace::Server
            && self.vision.server_answers() == Some(false)
            && !self.vision_helper_parts().iter().any(|p| p == "faces")
    }

    /// `faces.place`.
    pub(crate) fn people_place_json(&self) -> Value {
        json!({
            "place": self.people_place().key(),
            "chosen": self.vision.people_place.map(PeoplePlace::key),
            "signedIn": self.vision_signed_in(),
            "serverFinds": self.server_finds_people(),
            "serverAnswers": if self.vision_signed_in() { self.vision.server_answers() } else { None },
        })
    }
}
