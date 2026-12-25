//! For examples that would rather be told of whole conversations than of what changed in them.

use std::collections::HashMap;

use fireside_core::Event;
use fireside_core::dm::{Conversation, DmEvent};

/// Copies of the conversations, kept up to date by the events that go through [`Whole::of`].
#[derive(Default)]
pub struct Whole(HashMap<String, Conversation>);

impl Whole {
    /// The event, with all of the conversation in it if it's about a change to one.
    pub fn of(&mut self, event: Event) -> Event {
        match event {
            Event::Dm(DmEvent::Conversation(c)) => {
                self.0.insert(c.contact.uid.clone(), (*c).clone());
                Event::Dm(DmEvent::Conversation(c))
            }
            Event::Dm(DmEvent::Changed { peer, change }) => {
                let c = self.0.get_mut(&peer).expect("the whole of it comes first");
                c.apply(change);
                Event::Dm(DmEvent::Conversation(Box::new(c.clone())))
            }
            event => event,
        }
    }
}
