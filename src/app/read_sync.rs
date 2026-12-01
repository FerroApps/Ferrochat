//! "Read on another device": our phone (or another companion) read a chat.
//!
//! Two signals reach us (docs/protocol.md §5): a `read` / `played` receipt
//! sent by our OWN account (or `read-self`), and the app-state
//! `markChatAsRead` action. Both only lower the badge to what is still
//! unread after the read point, in memory and in the cache. Nothing is ever
//! sent back for them.

use iced::Task;

use super::message::{Done, Message};
use super::{App, blocking, store_task};
use crate::error::MaskedJid;
use crate::net::{ChatId, Event, ReceiptStatus};

impl App {
    /// A self read receipt: find the chat (direct chats only name ids) and
    /// how much stays unread after the newest message it covers.
    pub(super) fn on_read_elsewhere(
        &mut self,
        chat: Option<ChatId>,
        ids: Vec<String>,
    ) -> Task<Message> {
        let chat = chat.map(|c| self.lid_map.normalize(&c));
        let s = self.store.clone();
        blocking(
            move || {
                let mark = s
                    .locate_read(chat.as_deref(), &ids)
                    .ok()
                    .flatten()
                    .and_then(|(c, ts)| s.incoming_after(&c, ts).ok().map(|n| (c, ts, n)));
                (mark, ids)
            },
            |(mark, ids)| Message::done(Done::ReadElsewhere { mark, ids }),
        )
    }

    /// `markChatAsRead` with `read = true`: everything up to `upto` is read.
    pub(super) fn read_upto(&mut self, chat: ChatId, upto: i64) -> Task<Message> {
        let s = self.store.clone();
        blocking(
            move || s.incoming_after(&chat, upto).ok().map(|n| (chat, upto, n)),
            |mark| {
                Message::done(Done::ReadElsewhere {
                    mark,
                    ids: Vec::new(),
                })
            },
        )
    }

    pub(super) fn apply_read_elsewhere(
        &mut self,
        mark: Option<(ChatId, i64, u32)>,
        ids: Vec<String>,
    ) -> Task<Message> {
        let Some((chat, upto, remaining)) = mark else {
            tracing::debug!(ids = ids.len(), "read elsewhere: messages not cached");
            return Task::none();
        };
        let before = self.chats.get(&chat).map(|e| e.meta.unread);
        tracing::debug!(
            chat = %MaskedJid(&chat),
            upto,
            remaining,
            before = ?before,
            "read on another device"
        );
        // Already read there: do not receipt them again when focused here.
        if self.open.as_ref().is_some_and(|c| c.chat == chat) {
            self.pending_read = self.pending_read.min(remaining as usize);
        }
        let mut tasks = Vec::new();
        if let Some(n) = self.chats.read_elsewhere(&chat, remaining) {
            let c = chat.clone();
            tasks.push(store_task(&self.store, move |s| s.set_unread(&c, n)));
        }
        // "Message yourself": the phone reading our own messages is a tick.
        if !ids.is_empty() && self.own_jid.as_deref() == Some(chat.as_str()) {
            tasks.push(self.on_net(Event::Receipt {
                chat,
                ids,
                status: ReceiptStatus::Read,
                participant: None,
                timestamp: upto,
            }));
        }
        Task::batch(tasks)
    }
}
