//! Lyra's icon set: 24-unit SVG bodies drawn in the element's colour.

use rune::Icon;

macro_rules! stroke {
    ($name:ident, $id:literal, $d:literal) => {
        pub static $name: Icon = Icon {
            name: $id,
            view: 24.0,
            body: concat!(
                r#"<path d=""#, $d,
                r#"" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#
            ),
        };
    };
}

macro_rules! fill {
    ($name:ident, $id:literal, $d:literal) => {
        pub static $name: Icon = Icon {
            name: $id,
            view: 24.0,
            body: concat!(r#"<path d=""#, $d, r#"" fill="currentColor"/>"#),
        };
    };
}

fill!(
    HEART,
    "heart",
    "M12 20.6C11.7 20.6 11.4 20.5 11.2 20.3C6.4 16.4 3 13.3 3 9.4C3 6.5 5.2 4.3 8 4.3C9.6 4.3 11.1 5.1 12 6.3C12.9 5.1 14.4 4.3 16 4.3C18.8 4.3 21 6.5 21 9.4C21 13.3 17.6 16.4 12.8 20.3C12.6 20.5 12.3 20.6 12 20.6Z"
);
stroke!(
    SCAN_CODE,
    "scan-code",
    "M3 8V5Q3 3 5 3H8M16 3H19Q21 3 21 5V8M21 16V19Q21 21 19 21H16M8 21H5Q3 21 3 19V16M7 7H10V10H7ZM14 7H17V10H14ZM7 14H10V17H7ZM14 14H17V17M14 17H14.1"
);
stroke!(
    COFFEE,
    "coffee",
    "M3 9H17V14A6 6 0 0 1 11 20H9A6 6 0 0 1 3 14ZM17 10H18.5A3 3 0 0 1 18.5 16H17M6 3V5M10 3V5M14 3V5"
);
stroke!(
    COPY,
    "copy",
    "M10 8H19Q21 8 21 10V19Q21 21 19 21H10Q8 21 8 19V10Q8 8 10 8ZM4 15Q3 15 3 13V5Q3 3 5 3H13Q15 3 15 5"
);
stroke!(
    EXTERNAL,
    "external",
    "M14 4H20V10M20 4L11 13M18 14V19Q18 20 17 20H5Q4 20 4 19V7Q4 6 5 6H10"
);

/// The app's own icon, in its own colours.
pub static LYRA: Icon = Icon {
    name: "lyra",
    view: 512.0,
    body: include_str!("../../../packaging/lyra.svg"),
};

/// The envelope of the donation request, seen from behind, in parts that lie on each other. They
/// share a square view as wide as the envelope and start at its top left corner.
pub static ENVELOPE_BACK: Icon = Icon {
    name: "envelope-back",
    view: 348.0,
    body: r##"
    <defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="220" gradientUnits="userSpaceOnUse">
      <stop offset="0" stop-color="#2b1259"/><stop offset="1" stop-color="#43208a"/>
    </linearGradient></defs>
    <rect width="348" height="220" rx="14" fill="url(#g)"/>"##,
};

pub static ENVELOPE_FRONT: Icon = Icon {
    name: "envelope-front",
    view: 348.0,
    body: r##"
    <defs><linearGradient id="g" x1="0" y1="90" x2="0" y2="220" gradientUnits="userSpaceOnUse">
      <stop offset="0" stop-color="#8f63ea"/><stop offset="1" stop-color="#7545d2"/>
    </linearGradient></defs>
    <path d="M0 12Q0 3 7 8L174 134L341 8Q348 3 348 12V206A14 14 0 0 1 334 220H14A14 14 0 0 1 0 206Z" fill="#6a3bc4"/>
    <path d="M5 217L160 105Q174 95 188 105L343 217Q339 220 334 220H14Q9 220 5 217Z" fill="#4a2494" opacity=".35" transform="translate(0 -3)"/>
    <path d="M5 217L160 105Q174 95 188 105L343 217Q339 220 334 220H14Q9 220 5 217Z" fill="url(#g)"/>"##,
};

/// The flap while it is closed.
pub static ENVELOPE_FLAP: Icon = Icon {
    name: "envelope-flap",
    view: 348.0,
    body: r##"
    <defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="132" gradientUnits="userSpaceOnUse">
      <stop offset="0" stop-color="#7a49d8"/><stop offset="1" stop-color="#a57bf6"/>
    </linearGradient></defs>
    <path d="M0 14A14 14 0 0 1 14 0H334A14 14 0 0 1 348 14Q348 17 344 20L188 127Q174 137 160 127L4 20Q0 17 0 14Z" fill="url(#g)"/>"##,
};

/// The inside of the flap, which shows once it is open. It goes on below the fold, behind the
/// rounded corners of the envelope.
pub static ENVELOPE_LINER: Icon = Icon {
    name: "envelope-liner",
    view: 348.0,
    body: r##"
    <path d="M4 112L160 5Q174 -5 188 5L344 112Q348 115 348 118V150H0V118Q0 115 4 112Z" fill="#5a2eb0"/>
    <path d="M30 132L163 34Q174 26 185 34L318 132Z" fill="#ffce63"/>
    <path d="M52 132L163 50Q174 42 185 50L296 132Z" fill="#ff755b"/>
    <path d="M74 132L163 66Q174 58 185 66L274 132Z" fill="#fc4092"/>
    <path d="M96 132L163 82Q174 74 185 82L252 132Z" fill="#ac71ff"/>
    <path d="M118 132L163 98Q174 90 185 98L230 132Z" fill="#2b1259"/>"##,
};

pub static RIBBON: Icon = Icon {
    name: "ribbon",
    view: 380.0,
    body: r##"
    <defs>
      <path id="wave" d="M-10 150C72 150 75 229 180 195S307 144 390 192"/>
      <path id="glint" d="M0 -11Q1 -1 9 0Q1 1 0 11Q-1 1 -9 0Q-1 -1 0 -11"/>
    </defs>
    <g fill="none" stroke-width="11">
      <use href="#wave" y="-15" stroke="#ffce63"/>
      <use href="#wave" y="-5" stroke="#ff755b"/>
      <use href="#wave" y="5" stroke="#fc4092"/>
      <use href="#wave" y="15" stroke="#ac71ff"/>
    </g>
    <g fill="#fff3b9">
      <use href="#glint" transform="translate(105 152)"/>
      <use href="#glint" transform="translate(294 222) scale(1.2)"/>
      <use href="#glint" transform="translate(34 218) scale(.7)"/>
      <use href="#glint" transform="translate(345 136) scale(.6)"/>
    </g>
    <g fill="#ff8ba8">
      <use href="#glint" transform="translate(82 138) scale(.53)"/>
      <use href="#glint" transform="translate(260 243) scale(.6)"/>
      <circle cx="53" cy="246" r="2.5"/><circle cx="315" cy="210" r="2.5"/>
    </g>"##,
};

fill!(
    PLAY,
    "play",
    "M7.2 4.6C7.2 3.8 8.1 3.3 8.8 3.7L19.6 10.6C20.3 11 20.3 12 19.6 12.4L8.8 19.3C8.1 19.7 7.2 19.2 7.2 18.4Z"
);
fill!(
    PAUSE,
    "pause",
    "M6.5 4.5H9.5C10.1 4.5 10.5 4.9 10.5 5.5V18.5C10.5 19.1 10.1 19.5 9.5 19.5H6.5C5.9 19.5 5.5 19.1 5.5 18.5V5.5C5.5 4.9 5.9 4.5 6.5 4.5ZM14.5 4.5H17.5C18.1 4.5 18.5 4.9 18.5 5.5V18.5C18.5 19.1 18.1 19.5 17.5 19.5H14.5C13.9 19.5 13.5 19.1 13.5 18.5V5.5C13.5 4.9 13.9 4.5 14.5 4.5Z"
);
fill!(
    NEXT,
    "next",
    "M3.5 6.2C3.5 5.5 4.3 5 4.9 5.4L12 10.2V6.2C12 5.5 12.8 5 13.4 5.4L20.6 10.3C21.1 10.7 21.1 11.4 20.6 11.8L13.4 16.7C12.8 17.1 12 16.6 12 15.9V11.9L4.9 16.7C4.3 17.1 3.5 16.6 3.5 15.9Z"
);
fill!(
    PREV,
    "prev",
    "M20.5 6.2C20.5 5.5 19.7 5 19.1 5.4L12 10.2V6.2C12 5.5 11.2 5 10.6 5.4L3.4 10.3C2.9 10.7 2.9 11.4 3.4 11.8L10.6 16.7C11.2 17.1 12 16.6 12 15.9V11.9L19.1 16.7C19.7 17.1 20.5 16.6 20.5 15.9Z"
);
stroke!(
    INFINITY,
    "autoplay",
    "M12 12C9.5 8.5 8.5 7.4 6.6 7.4C2.6 7.4 2.6 16.6 6.6 16.6C10.4 16.6 13.6 7.4 17.4 7.4C21.4 7.4 21.4 16.6 17.4 16.6C15.5 16.6 14.5 15.5 12 12Z"
);
stroke!(
    SHUFFLE,
    "shuffle",
    "M3 7H6.5C8.2 7 9.2 7.8 10.2 9.2L13.8 14.8C14.8 16.2 15.8 17 17.5 17H21M18 4L21 7L18 10M3 17H6.5C8.2 17 9.2 16.2 10.2 14.8M13.8 9.2C14.8 7.8 15.8 7 17.5 7H21M18 14L21 17L18 20"
);
stroke!(
    REPEAT,
    "repeat",
    "M17 3L20 6L17 9M4 11V10C4 7.8 5.8 6 8 6H20M7 21L4 18L7 15M20 13V14C20 16.2 18.2 18 16 18H4"
);
stroke!(
    REPEAT_ONE,
    "repeat-one",
    "M17 3L20 6L17 9M4 11V10C4 7.8 5.8 6 8 6H20M7 21L4 18L7 15M20 13V14C20 16.2 18.2 18 16 18H4M11.2 10.2L12.6 9.4V14.6"
);
stroke!(
    HOME,
    "home",
    "M4 10.5L12 4L20 10.5V19C20 19.6 19.6 20 19 20H15V14.5H9V20H5C4.4 20 4 19.6 4 19Z"
);
fill!(
    STAR,
    "star",
    "M12 4.8L14.2 9.3L19.1 9.9L15.4 13.3L16.4 18.2L12 15.7L7.6 18.2L8.6 13.3L4.9 9.9L9.8 9.3Z"
);
stroke!(
    STAR_OUTLINE,
    "star-outline",
    "M12 4.4L14.3 9L19.4 9.7L15.7 13.3L16.6 18.4L12 16L7.4 18.4L8.3 13.3L4.6 9.7L9.7 9Z"
);
stroke!(
    RADIO,
    "radio",
    "M4.5 9.5C6.6 7.2 9.2 6 12 6C14.8 6 17.4 7.2 19.5 9.5M7.2 12.2C8.5 10.8 10.2 10 12 10C13.8 10 15.5 10.8 16.8 12.2M12 14.2V20.2M9.2 20.2H14.8"
);
stroke!(
    SEARCH,
    "search",
    "M10.8 18.1C14.8 18.1 18.1 14.8 18.1 10.8C18.1 6.8 14.8 3.5 10.8 3.5C6.8 3.5 3.5 6.8 3.5 10.8C3.5 14.8 6.8 18.1 10.8 18.1ZM16 16L20.5 20.5"
);
stroke!(
    CLOCK,
    "clock",
    "M12 21C17 21 21 17 21 12C21 7 17 3 12 3C7 3 3 7 3 12C3 17 7 21 12 21ZM12 7.5V12L15 14"
);
stroke!(
    ALBUM,
    "album",
    "M12 21C17 21 21 17 21 12C21 7 17 3 12 3C7 3 3 7 3 12C3 17 7 21 12 21ZM12 14.2C13.2 14.2 14.2 13.2 14.2 12C14.2 10.8 13.2 9.8 12 9.8C10.8 9.8 9.8 10.8 9.8 12C9.8 13.2 10.8 14.2 12 14.2Z"
);
stroke!(
    NOTE,
    "note",
    "M9 18.5C9 20 7.9 21 6.5 21C5.1 21 4 20 4 18.5C4 17 5.1 16 6.5 16C7.9 16 9 17 9 18.5ZM9 18.5V5.5L20 3V16M20 16C20 17.5 18.9 18.5 17.5 18.5C16.1 18.5 15 17.5 15 16C15 14.5 16.1 13.5 17.5 13.5C18.9 13.5 20 14.5 20 16Z"
);
stroke!(
    PLAYLIST,
    "playlist",
    "M4 6H16M4 11H16M4 16H10M15 19.5V13.5L20 16.5Z"
);
stroke!(
    ARTIST,
    "artist",
    "M15.2 8.5C15.2 10.3 13.8 11.7 12 11.7C10.2 11.7 8.8 10.3 8.8 8.5C8.8 6.7 10.2 5.3 12 5.3C13.8 5.3 15.2 6.7 15.2 8.5ZM6.8 19.2C7.6 15.6 9.4 14 12 14C14.6 14 16.4 15.6 17.2 19.2"
);
fill!(
    MADE,
    "made",
    "M12 4.8L13.9 9.4H18.7L14.8 12.3L16.2 17.2L12 14.4L7.8 17.2L9.2 12.3L5.3 9.4H10.1Z"
);
// Filled cog, not a stroked zigzag. A 1.9 stroke over teeth only ~2 units deep
// closes every valley, so at the sidebar's 15.5 pt the gear painted as a ring.
pub static SETTINGS: Icon = Icon {
    name: "settings",
    view: 24.0,
    body: concat!(
        r#"<path fill="currentColor" fill-rule="evenodd" d=""#,
        "M10.1 6.9L10.4 2.7L13.6 2.7L13.9 6.9L15.4 7.8L19.2 6L20.8 8.7L17.3 11.1L17.3 12.9L20.8 15.3L19.2 18L15.4 16.2L13.9 17.1L13.6 21.3L10.4 21.3L10.1 17.1L8.6 16.2L4.8 18L3.2 15.3L6.7 12.9L6.7 11.1L3.2 8.7L4.8 6L8.6 7.8Z",
        "M12 9C13.7 9 15 10.3 15 12C15 13.7 13.7 15 12 15C10.3 15 9 13.7 9 12C9 10.3 10.3 9 12 9Z",
        r#""/>"#,
    ),
};
stroke!(
    SIDEBAR,
    "sidebar",
    "M5 4H19C20.1 4 21 4.9 21 6V18C21 19.1 20.1 20 19 20H5C3.9 20 3 19.1 3 18V6C3 4.9 3.9 4 5 4ZM9.5 4V20"
);
stroke!(BACK, "back", "M15 5L8 12L15 19");
stroke!(FORWARD, "forward", "M9 5L16 12L9 19");
stroke!(DOWNLOAD, "download", "M12 3v12M7 10l5 5 5-5M4 16v4h16v-4");
stroke!(CHEVRON_DOWN, "chevron-down", "M5 9L12 16L19 9");
stroke!(CHEVRON_RIGHT, "chevron-right", "M9.5 6L15.5 12L9.5 18");
stroke!(
    FOLDER,
    "folder",
    "M3 7Q3 5 5 5H9L11 7H19Q21 7 21 9V17Q21 19 19 19H5Q3 19 3 17Z"
);
/// The Apple-style bar uses quotes for Lyrics and a list without an add action.
pub static BAR_LYRICS: Icon = Icon {
    name: "bar-lyrics",
    view: 24.0,
    body: concat!(
        r#"<path d="M6 3.6H18Q21.4 3.6 21.4 7V14.2Q21.4 17.6 18 17.6H11.6L6.8 21.4V17.6H6Q2.6 17.6 2.6 14.2V7Q2.6 3.6 6 3.6Z" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linejoin="round"/>"#,
        r#"<path d="M9.4 7.8A1.8 1.8 0 0 0 9.2 11.4Q9.2 12.2 8.4 13Q8.1 13.4 8.7 13.5C11.6 12.4 12.1 7.8 9.4 7.8ZM14.8 7.8A1.8 1.8 0 0 0 14.6 11.4Q14.6 12.2 13.8 13Q13.5 13.4 14.1 13.5C17 12.4 17.5 7.8 14.8 7.8Z" fill="currentColor"/>"#
    ),
};

pub static BAR_QUEUE: Icon = Icon {
    name: "bar-queue",
    view: 24.0,
    body: concat!(
        r#"<path d="M8 5.5H21M8 12H21M8 18.5H21" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>"#,
        r#"<g fill="currentColor"><circle cx="3.5" cy="5.5" r="1.45"/><circle cx="3.5" cy="12" r="1.45"/><circle cx="3.5" cy="18.5" r="1.45"/></g>"#
    ),
};

macro_rules! bar_speaker {
    ($name:ident, $id:literal, $waves:literal) => {
        pub static $name: Icon = Icon {
            name: $id,
            view: 24.0,
            body: concat!(
                r#"<path d="M2 9.7Q2 8.5 3.2 8.5H6.3L11 4.5Q12.6 3.2 12.6 5.2V18.8Q12.6 20.8 11 19.5L6.3 15.5H3.2Q2 15.5 2 14.3Z" fill="currentColor"/>"#,
                r#"<path d=""#, $waves,
                r#"" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>"#
            ),
        };
    };
}

bar_speaker!(
    BAR_VOLUME,
    "bar-volume",
    "M16 9Q18.6 12 16 15M19 6.3Q23.8 12 19 17.7"
);
bar_speaker!(BAR_VOLUME_LOW, "bar-volume-low", "M16 9Q18.6 12 16 15");
bar_speaker!(
    BAR_VOLUME_MUTED,
    "bar-volume-muted",
    "M16 9.5L21 14.5M16 14.5L21 9.5"
);

stroke!(
    LYRICS,
    "lyrics",
    "M4 5.5C4 4.7 4.7 4 5.5 4H18.5C19.3 4 20 4.7 20 5.5V15C20 15.8 19.3 16.5 18.5 16.5H10L6 20V16.5H5.5C4.7 16.5 4 15.8 4 15ZM8 8.5H16M8 12H13"
);
stroke!(
    MIC,
    "mic",
    "M12 3.5A3 3 0 0 1 15 6.5V11.5A3 3 0 0 1 9 11.5V6.5A3 3 0 0 1 12 3.5ZM6.5 11A5.5 5.5 0 0 0 17.5 11M12 16.5V20.5M9 20.5H15"
);
stroke!(
    QUEUE,
    "queue",
    "M4 6H20M4 11H20M4 16H12M16 14.5V20.5M19 17.5H13"
);
stroke!(
    VOLUME,
    "volume",
    "M4 9.5H7.5L12 5.5V18.5L7.5 14.5H4ZM15.5 9C16.4 9.8 17 10.8 17 12C17 13.2 16.4 14.2 15.5 15M18.2 6.5C19.9 7.9 21 9.8 21 12C21 14.2 19.9 16.1 18.2 17.5"
);
stroke!(
    VOLUME_LOW,
    "volume-low",
    "M4 9.5H7.5L12 5.5V18.5L7.5 14.5H4ZM15.5 9C16.4 9.8 17 10.8 17 12C17 13.2 16.4 14.2 15.5 15"
);
stroke!(
    VOLUME_MUTED,
    "volume-muted",
    "M4 9.5H7.5L12 5.5V18.5L7.5 14.5H4ZM15.5 8.75L22 15.25M22 8.75L15.5 15.25"
);
fill!(
    GRIP,
    "grip",
    "M5 7.5H19C19.6 7.5 20 7.9 20 8.5V9C20 9.6 19.6 10 19 10H5C4.4 10 4 9.6 4 9V8.5C4 7.9 4.4 7.5 5 7.5ZM5 14H19C19.6 14 20 14.4 20 15V15.5C20 16.1 19.6 16.5 19 16.5H5C4.4 16.5 4 16.1 4 15.5V15C4 14.4 4.4 14 5 14Z"
);
// Filled discs. A 0.1-unit stroke with a round cap is under a pixel at 14 pt
// (max coverage 10/255 at 11 px) so the button painted blank.
pub static MORE: Icon = Icon {
    name: "more",
    view: 24.0,
    body: r#"<circle cx="5.5" cy="12" r="1.7" fill="currentColor"/><circle cx="12" cy="12" r="1.7" fill="currentColor"/><circle cx="18.5" cy="12" r="1.7" fill="currentColor"/>"#,
};
stroke!(CLOSE, "close", "M6 6L18 18M18 6L6 18");
stroke!(
    EXPAND,
    "expand",
    "M14 4H20V10M10 20H4V14M20 4L13.5 10.5M4 20L10.5 13.5"
);
stroke!(CHECK, "check", "M5 12.5L10 17.5L19 7");
pub static INFO: Icon = Icon {
    name: "info",
    view: 24.0,
    body: concat!(
        r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.9"/>"#,
        r#"<path d="M12 11.2V16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>"#,
        r#"<circle cx="12" cy="8.1" r="1.15" fill="currentColor"/>"#,
    ),
};
pub static ALERT: Icon = Icon {
    name: "alert",
    view: 24.0,
    body: concat!(
        r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.9"/>"#,
        r#"<path d="M12 7.5V12.8" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>"#,
        r#"<circle cx="12" cy="16.1" r="1.15" fill="currentColor"/>"#,
    ),
};
stroke!(PLUS, "plus", "M12 6V18M6 12H18");
stroke!(
    LOCK,
    "lock",
    "M7 10.5V8C7 5.2 9.2 3 12 3C14.8 3 17 5.2 17 8V10.5M6 10.5H18C18.6 10.5 19 10.9 19 11.5V20C19 20.6 18.6 21 18 21H6C5.4 21 5 20.6 5 20V11.5C5 10.9 5.4 10.5 6 10.5Z"
);
// Filled bars, not hairline strokes. `V12.01` round caps vanish at the 10.5 pt
// badge, and a 1.9 stroke on 4-unit centres merges the rest into one peak.
fill!(
    WAVE,
    "wave",
    "M2.4 9.6H4.8V14.4H2.4ZM8 6.4H10.4V17.6H8ZM13.6 4.2H16V19.8H13.6ZM19.2 7.6H21.6V16.4H19.2Z"
);
// Three overlapping waves for lossless audio in the macOS play bar. Drawn as nine filled
// subpaths (with clean crossing knockouts and seamless thin-to-crown tapers) so the ends stay
// crisp at 1x, 2x and 3x without a stroked seam.
pub static LOSSLESS: Icon = Icon {
    name: "lossless",
    view: 24.0,
    body: concat!(
        r#"<path fill="currentColor" d=""#,
        "M1.93 12.89C2.08 11.69 2.3 10.47 2.63 9.3C2.81 8.65 3.03 8 3.34 7.39C4.36 5.43 6.44 5.09 7.83 6.89C9.61 9.19 10.1 12.36 11.11 15.02C11.18 15.2 11.25 15.38 11.33 15.56C11.68 16.43 12.33 17.92 13.5 17.58L14 18.05C13.77 18.17 13.54 18.27 13.28 18.32C11.91 18.57 10.93 17.54 10.29 16.47C8.74 13.89 8.33 10.82 7.08 8.11C6.92 7.76 6.74 7.42 6.52 7.1C5.94 6.25 5.06 6.15 4.34 6.91C3.6 7.71 3.22 8.84 2.93 9.87C2.66 10.86 2.49 11.88 2.34 12.91C2.31 13.18 1.89 13.17 1.93 12.89Z",
        "M14.73 16.38C14.84 16.17 14.95 15.95 15.05 15.73L15.35 16.31C15.26 16.51 15.16 16.7 15.06 16.88Z",
        "M15.98 12.51C16.07 12.04 16.14 11.57 16.21 11.09C16.24 10.82 16.66 10.83 16.62 11.11C16.53 11.85 16.4 12.58 16.25 13.31Z",
        "M4.65 12.89C4.9 10.95 5.25 8.85 6.22 7.12L6.55 7.62C5.65 9.23 5.32 11.1 5.07 12.91C5.03 13.18 4.62 13.17 4.65 12.89Z",
        "M7.28 5.95C7.51 5.83 7.74 5.73 8 5.68C9.26 5.45 10.21 6.32 10.85 7.31C11.51 8.34 11.95 9.49 12.35 10.63C12.83 12.02 13.25 13.44 13.76 14.82C13.84 15.02 13.91 15.22 14 15.42C14.06 15.58 14.12 15.74 14.2 15.89C14.57 16.69 15.16 17.89 16.23 17.58L16.72 18.05C16.49 18.17 16.26 18.27 16 18.32C14.74 18.55 13.79 17.68 13.15 16.69C12.49 15.66 12.05 14.51 11.65 13.37C11.17 11.98 10.75 10.56 10.24 9.18C10.16 8.98 10.09 8.78 10 8.58C9.94 8.42 9.88 8.26 9.8 8.11C9.43 7.31 8.84 6.11 7.77 6.42Z",
        "M17.45 16.38C18.35 14.77 18.68 12.9 18.93 11.09C18.97 10.82 19.38 10.83 19.35 11.11C19.1 13.05 18.75 15.15 17.78 16.88Z",
        "M7.38 12.89C7.47 12.15 7.6 11.42 7.75 10.69L8.02 11.49C7.93 11.96 7.86 12.43 7.79 12.91C7.76 13.18 7.34 13.17 7.38 12.89Z",
        "M8.65 7.69C8.74 7.49 8.84 7.3 8.94 7.12L9.27 7.62C9.16 7.83 9.05 8.05 8.95 8.27Z",
        "M10 5.95C10.23 5.83 10.46 5.73 10.72 5.68C12.09 5.43 13.07 6.46 13.71 7.53C15.26 10.11 15.67 13.18 16.92 15.89C17.08 16.24 17.26 16.58 17.48 16.9C18.06 17.75 18.94 17.85 19.66 17.09C20.4 16.29 20.78 15.16 21.07 14.13C21.34 13.14 21.51 12.12 21.66 11.09C21.69 10.82 22.11 10.83 22.07 11.11C21.92 12.31 21.7 13.53 21.37 14.7C21.19 15.35 20.97 16 20.66 16.61C19.64 18.57 17.56 18.91 16.17 17.11C14.39 14.81 13.9 11.64 12.89 8.98C12.82 8.8 12.75 8.62 12.67 8.44C12.32 7.57 11.67 6.08 10.5 6.42Z",
        r#""/>"#,
    ),
};
fill!(
    DOLBY,
    "dolby",
    "M3 5H5.5C9 5 11 8 11 12C11 16 9 19 5.5 19H3ZM21 5H18.5C15 5 13 8 13 12C13 16 15 19 18.5 19H21Z"
);
pub static AIRPLAY: Icon = Icon {
    name: "airplay",
    view: 24.0,
    body: concat!(
        r#"<path d="M5.7 15.6A7.5 7.5 0 1 1 18.3 15.6M8.5 13.8A4.2 4.2 0 1 1 15.5 13.8" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
        r#"<path d="M12 13.8L16.3 19.5H7.7Z" fill="currentColor"/>"#,
    ),
};
pub static SLIDERS: Icon = Icon {
    name: "sliders",
    view: 24.0,
    body: concat!(
        r#"<path d="M6 4.5V10.5M6 15.5V19.5M12 4.5V7.5M12 12.5V19.5M18 4.5V13.5M18 18.5V19.5" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>"#,
        r#"<circle cx="6" cy="13" r="2.1" fill="currentColor"/>"#,
        r#"<circle cx="12" cy="10" r="2.1" fill="currentColor"/>"#,
        r#"<circle cx="18" cy="16" r="2.1" fill="currentColor"/>"#,
    ),
};
stroke!(
    PIN,
    "pin",
    "M8.5 4.5H15.5M10 4.5V10L7.5 13.5H16.5L14 10V4.5M12 13.5V20"
);
stroke!(
    MINI_STRIP,
    "mini-strip",
    "M4 8.5C4 7.7 4.7 7 5.5 7H18.5C19.3 7 20 7.7 20 8.5V15.5C20 16.3 19.3 17 18.5 17H5.5C4.7 17 4 16.3 4 15.5ZM9.5 7V17"
);
stroke!(
    MINI_SQUARE,
    "mini-square",
    "M5 5.5C5 4.7 5.7 4 6.5 4H17.5C18.3 4 19 4.7 19 5.5V18.5C19 19.3 18.3 20 17.5 20H6.5C5.7 20 5 19.3 5 18.5ZM5 15H19"
);
stroke!(
    VIEW_GRID,
    "view-grid",
    "M4.5 4.5H10V10H4.5ZM14 4.5H19.5V10H14ZM4.5 14H10V19.5H4.5ZM14 14H19.5V19.5H14Z"
);
stroke!(
    VIEW_LIST,
    "view-list",
    "M4 6.5H5.5M9 6.5H20M4 12H5.5M9 12H20M4 17.5H5.5M9 17.5H20"
);

#[cfg(test)]
#[path = "icons_tests.rs"]
mod tests;

// Audio output kinds (playbar Audio Output popover, Settings → Playback).
stroke!(
    SPEAKER,
    "speaker",
    "M7.5 3.5H16.5C17.6 3.5 18.5 4.4 18.5 5.5V18.5C18.5 19.6 17.6 20.5 16.5 20.5H7.5C6.4 20.5 5.5 19.6 5.5 18.5V5.5C5.5 4.4 6.4 3.5 7.5 3.5ZM15 14.5A3 3 0 1 1 9 14.5A3 3 0 1 1 15 14.5ZM12.9 8A0.9 0.9 0 1 1 11.1 8A0.9 0.9 0 1 1 12.9 8Z"
);
stroke!(
    HEADPHONES,
    "headphones",
    "M4.5 15.5V12A7.5 7.5 0 0 1 19.5 12V15.5M4.5 14.5H6.5C7.3 14.5 8 15.2 8 16V18.5C8 19.3 7.3 20 6.5 20H6C5.2 20 4.5 19.3 4.5 18.5ZM19.5 14.5H17.5C16.7 14.5 16 15.2 16 16V18.5C16 19.3 16.7 20 17.5 20H18C18.8 20 19.5 19.3 19.5 18.5Z"
);
stroke!(
    DISPLAY,
    "display",
    "M4.5 4.5H19.5C20.3 4.5 21 5.2 21 6V15C21 15.8 20.3 16.5 19.5 16.5H4.5C3.7 16.5 3 15.8 3 15V6C3 5.2 3.7 4.5 4.5 4.5ZM12 16.5V19.5M8.5 19.5H15.5"
);
stroke!(
    DAC,
    "dac",
    "M8 3.5H16C16.8 3.5 17.5 4.2 17.5 5V15C17.5 15.8 16.8 16.5 16 16.5H8C7.2 16.5 6.5 15.8 6.5 15V5C6.5 4.2 7.2 3.5 8 3.5ZM13.6 11.5A1.6 1.6 0 1 1 10.4 11.5A1.6 1.6 0 1 1 13.6 11.5ZM10 7H14M12 16.5V20.5"
);
stroke!(
    BLUETOOTH,
    "bluetooth",
    "M7 7.5L17 16.5L12 20.5V3.5L17 7.5L7 16.5"
);

// Sidebar wordmarks. Apple Music artwork from https://music.apple.com/us/new.
pub static APPLE_MUSIC_WORDMARK: Icon = Icon {
    name: "apple-music-wordmark",
    view: 152.0,
    body: r#"<path transform="translate(4 4)" fill="currentColor" d="M54.855 26.375h6.786V15.117c0-4.754-2.793-7.68-7.703-7.68-3.38 0-6.055 1.489-7.266 4.192h.035c-.953-2.672-3.34-4.191-6.715-4.191-3.191 0-5.715 1.417-6.82 3.882h-.102V7.883h-6.785v18.492h6.785v-9.547c0-2.719 1.465-4.414 3.953-4.414 2.352 0 3.547 1.488 3.547 4.191v9.77h6.785v-9.547c0-2.719 1.465-4.414 3.958-4.414 2.351 0 3.542 1.488 3.542 4.191Zm16.93.445c3.684 0 6.324-1.508 7.586-4.02h.102v3.575h6.789V7.883h-6.79v9.238c0 2.942-1.925 4.719-4.824 4.719-2.828 0-4.312-1.606-4.312-4.5V7.883H63.55v10.894c0 5.133 3.086 8.043 8.234 8.043m27.418 0c6.715 0 10.738-2.379 10.738-6.312v-.035c0-3.047-2.027-4.723-7.007-5.305l-4.91-.582c-2.266-.274-2.965-.664-2.965-1.504v-.016c0-1.027 1.277-1.609 3.582-1.609 2.52 0 4.039.734 4.277 2.105h6.394c-.374-3.765-4.042-6.124-10.757-6.124-6.446 0-10.297 2.238-10.297 6.09v.015c0 3.113 2.25 4.96 6.902 5.543l4.637.582c2.457.309 3.137.652 3.137 1.523v.016c0 1.027-1.313 1.594-3.68 1.594-2.797 0-4.383-.582-4.793-2.106h-6.766c.34 3.867 4.48 6.125 11.508 6.125m15.7-20.425c2.113 0 3.562-1.352 3.562-3.114 0-1.746-1.45-3.097-3.563-3.097s-3.562 1.351-3.562 3.097c0 1.762 1.45 3.114 3.562 3.114m-3.39 1.488h6.785v18.492h-6.785Zm20.781 14.23c-3.426 0-5.457-1.828-5.457-4.976v-.016c0-3.117 2.062-4.98 5.457-4.98 2.574 0 4.586 1.043 5.012 3.011h6.527c-.594-4.84-4.941-7.714-11.727-7.714-7.656 0-12.242 3.695-12.242 9.664v.035c0 5.988 4.551 9.683 12.242 9.683 6.786 0 11.133-2.875 11.727-7.715h-6.527c-.446 1.965-2.438 3.008-5.012 3.008M16.078 6.56c-2.164-.16-4 1.214-5.027 1.214-1.04 0-2.645-1.18-4.344-1.148-2.23.035-4.289 1.305-5.441 3.309-2.317 4.039-.59 10.023 1.668 13.3 1.105 1.602 2.421 3.407 4.152 3.344 1.668-.066 2.297-1.082 4.312-1.082 2.012 0 2.579 1.082 4.34 1.047 1.793-.031 2.93-1.633 4.028-3.242 1.27-1.86 1.789-3.66 1.82-3.754-.04-.016-3.496-1.348-3.531-5.344-.032-3.34 2.718-4.945 2.843-5.023-1.558-2.305-3.968-2.559-4.82-2.621m-1.336-2.164c.922-1.114 1.54-2.668 1.371-4.215-1.324.054-2.925.886-3.875 2-.851.988-1.597 2.57-1.394 4.082 1.476.117 2.98-.75 3.898-1.867"/>"#,
};

// Custom Lyra lettering with a wide bowl, low shoulder and short descender.
pub static LYRA_WORDMARK: Icon = Icon {
    name: "lyra-wordmark",
    view: 82.0,
    body: r#"<path fill="currentColor" fill-rule="evenodd" d="
    M1 1H8.5V20H20V26H1Z
    M22.6 1H29.6V6H22.6Z
    M22.6 8H29.6V26H22.6Z
    M33.4 8H40.1V12C41.6 8.9 44.5 7.4 49.4 7.6V13.6C43.9 13 40.4 14.7 40.4 19.5V26H33.4Z
    M50 17C50 11 54.3 7.4 61 7.4C67.8 7.4 71.7 11.2 71.7 18.6H56.8C57.1 21.2 58.7 22.4 61.4 22.4C63.3 22.4 64.5 21.8 65.1 20.6H71.4C70.3 24.5 66.8 26.6 61.2 26.6C54.3 26.6 50 23 50 17Z
    M56.9 14.9H65.1C64.7 12.6 63.3 11.4 61.1 11.4C58.7 11.4 57.3 12.6 56.9 14.9Z
    M74.8 1H81.8V26H74.8Z"/>"#,
};
