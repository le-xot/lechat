#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Twitch,
    Streamx,
}

impl Platform {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::Streamx => "streamx",
        }
    }

    pub fn badge_letter(&self) -> &'static str {
        match self {
            Self::Twitch => "T",
            Self::Streamx => "S",
        }
    }

    pub fn badge_color(&self) -> [u8; 3] {
        match self {
            Self::Twitch => [0x91, 0x46, 0xFF],
            Self::Streamx => [0x00, 0xDC, 0x82],
        }
    }
}

/// Title and category of the stream, as the platform reports them.
///
/// Only Twitch is asked: its chat socket carries no stream metadata, so a
/// detached job in the Twitch provider fetches this separately. Off the air the
/// fields hold the last broadcast, so the streamer still sees the title they
/// will most likely reuse instead of an empty stub.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub live: bool,
    pub title: String,
    pub category: String,
}

impl StreamInfo {
    /// Nothing is known: a channel that never streamed, or a fetch that has not
    /// answered yet.
    pub fn is_blank(&self) -> bool {
        self.title.trim().is_empty() && self.category.trim().is_empty()
    }

    /// Title with collapsed whitespace: Twitch titles may contain line breaks.
    pub fn title_text(&self) -> String {
        collapse_whitespace(&self.title)
    }

    /// Category with collapsed whitespace.
    pub fn category_text(&self) -> String {
        collapse_whitespace(&self.category)
    }

    /// One line for tooltips: `title | category`, keeping whichever side
    /// exists.
    pub fn headline(&self) -> String {
        let title = self.title_text();
        let category = self.category_text();
        match (title.is_empty(), category.is_empty()) {
            (false, false) => format!("{title} | {category}"),
            (false, true) => title,
            (true, false) => category,
            (true, true) if self.live => "в эфире".to_string(),
            (true, true) => "офлайн".to_string(),
        }
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Author {
    pub name: String,
    pub color: Option<[u8; 3]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmotePart {
    pub name: String,
    pub uri: String,
    pub aspect: f32,
    pub zero_width: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    Emote(EmotePart),
    Link(String),
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: String,
    pub platform: Platform,
    pub channel: String,
    pub author: Author,
    pub parts: Vec<Part>,
    pub ts_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NativeEmote {
    pub start: usize,
    pub end: usize,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub enum Entry {
    Msg(Message),
    Note {
        text: String,
        ts_ms: i64,
    },
}

/// Identity of a feed row. Stable while the entry stays in the feed, which is
/// what a height cache needs: entries are evicted from the front, so indices
/// shift but identities do not.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    Message(Platform, String),
    Note(i64, String),
}

impl Entry {
    pub fn key(&self) -> RowKey {
        match self {
            Self::Msg(message) => RowKey::Message(message.platform, message.id.clone()),
            Self::Note { text, ts_ms } => RowKey::Note(*ts_ms, text.clone()),
        }
    }
}

impl Entry {
    pub fn ts_ms(&self) -> i64 {
        match self {
            Self::Msg(m) => m.ts_ms,
            Self::Note { ts_ms, .. } => *ts_ms,
        }
    }

    pub fn message(&self) -> Option<&Message> {
        match self {
            Self::Msg(m) => Some(m),
            Self::Note { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(title: &str, category: &str) -> StreamInfo {
        StreamInfo {
            live: true,
            title: title.to_string(),
            category: category.to_string(),
        }
    }

    #[test]
    fn headline_is_title_and_category_separated_by_a_bar() {
        assert_eq!(
            live("Clair Obscur. День 2", "Clair Obscur: Expedition 33").headline(),
            "Clair Obscur. День 2 | Clair Obscur: Expedition 33"
        );
    }

    #[test]
    fn headline_collapses_line_breaks_in_titles() {
        assert_eq!(
            live("куда  \nнадо\tидти", "Art").headline(),
            "куда надо идти | Art"
        );
    }

    #[test]
    fn headline_survives_a_missing_title_or_category() {
        assert_eq!(live("", "Art").headline(), "Art");
        assert_eq!(live("Стрим", "").headline(), "Стрим");
        assert_eq!(live("", "").headline(), "в эфире");
    }

    #[test]
    fn offline_channel_shows_its_last_broadcast() {
        let last = StreamInfo {
            live: false,
            title: "киберпук".into(),
            category: "Cyberpunk 2077".into(),
        };
        assert_eq!(last.headline(), "киберпук | Cyberpunk 2077");
        assert!(!last.is_blank());
    }

    #[test]
    fn a_channel_that_never_streamed_has_no_title_to_show() {
        assert_eq!(StreamInfo::default().headline(), "офлайн");
        assert!(StreamInfo::default().is_blank());
    }
}
