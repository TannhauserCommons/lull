//! Switches for work that lands on main unfinished (ADR-0096). Each is off unless `LULL_FLAGS`
//! names it, so what ships is exactly lull without it. The hub asks `ctx.config.flags.on(&X)`;
//! the web UI gets the names that are on in `/health` and asks `App.flag('name')`.
//!
//! Adding one: a `pub const` [`Flag`] below and its entry in [`FLAGS`], in the first commit of the
//! work. Finishing the work removes both, with the code paths for off.

use std::collections::BTreeSet;

/// One switch: its name in `LULL_FLAGS` and the web UI, what it turns on, who finishes it, and the release area
/// it belongs to (an id in `scripts/release-areas.tsv`): an area with a switch left is a batch not yet complete
/// (ADR-0098).
#[derive(Debug, PartialEq, Eq)]
pub struct Flag {
    pub name: &'static str,
    pub about: &'static str,
    pub owner: &'static str,
    pub area: &'static str,
}

/// A hub installed as the Linux package or the image updates itself when a paired device asks (ADR-0090).
pub const HUB_SELF_UPDATE: Flag = Flag {
    name: "hub-self-update",
    about: "Update in Settings › App updates the server itself, from the release's signed hub kit",
    owner: "hub",
    area: "hub",
};

/// "Keep lull running when closed" in the desktop app's Settings (ADR-0090): it starts at login without a window,
/// close hides it, and the computer stays awake on mains power while it is the hub.
pub const KEEP_RUNNING: Flag = Flag {
    name: "keep-running",
    about: "Settings › App offers Keep lull running when closed, when this computer is the hub",
    owner: "app",
    area: "apps",
};

/// Listen along: friends follow the host's queue and position in a private, end-to-end encrypted room (ADR-0106).
pub const LISTEN_ALONG: Flag = Flag {
    name: "listen-along",
    about: "Listen along with friends: they follow your queue and position in a private room, through a room endpoint",
    owner: "web",
    area: "playing",
};

/// Namesakes are told apart by anchors, and a name shared by several artists is a page of them (ADR-0035).
pub const NAMESAKES: Flag = Flag {
    name: "namesakes",
    about: "Artists sharing a name are told apart by their ids and works; a shared name opens a page of them",
    owner: "discovery",
    area: "search",
};

/// The listener's credentials live in the system keyring or a file only lull's user can read, never in the
/// database (ADR-0091).
pub const SECRETS: Flag = Flag {
    name: "secrets",
    about: "Passwords and keys move out of the database into the system keyring, or a file only lull can read",
    owner: "hub",
    area: "hub",
};

/// Search shows one row per song, with its versions and pooled sources (discovery.md#song-groups).
pub const SONG_GROUPS: Flag = Flag {
    name: "song-groups",
    about: "Search shows one row per song, with Versions, pooled Sources and a Play that picks the best copy",
    owner: "discovery",
    area: "search",
};

/// Switches whose work is finished: their names are still accepted in `LULL_FLAGS` and turn
/// nothing on, so a hub that had one on keeps starting after the release that removes it.
const FINISHED: &[&str] = &["personal-search"];

/// Every switch there is. Empty while nothing is unfinished.
pub const FLAGS: &[&Flag] = &[
    &HUB_SELF_UPDATE,
    &KEEP_RUNNING,
    &LISTEN_ALONG,
    &NAMESAKES,
    &SECRETS,
    &SONG_GROUPS,
];

/// The switches that are on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags(BTreeSet<&'static str>);

impl Flags {
    /// `LULL_FLAGS`: names separated by commas. A name that isn't a switch is an error, so a typo
    /// never leaves a feature quietly off.
    pub fn parse(list: &str) -> Result<Flags, String> {
        parse_in(list, FLAGS)
    }

    pub fn on(&self, flag: &Flag) -> bool {
        self.0.contains(flag.name)
    }

    /// The names that are on, for the web UI.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.0.iter().copied()
    }
}

fn parse_in(list: &str, known: &[&Flag]) -> Result<Flags, String> {
    let mut on = BTreeSet::new();
    for name in list
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty() && !FINISHED.contains(n))
    {
        let flag = known.iter().find(|f| f.name == name).ok_or_else(|| match known.len() {
            0 => format!("{name:?} is not a switch (there are none now)"),
            _ => format!(
                "{name:?} is not a switch; there are {}",
                known.iter().map(|f| f.name).collect::<Vec<_>>().join(", ")
            ),
        })?;
        on.insert(flag.name);
    }
    Ok(Flags(on))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEEP_CUTS: Flag = Flag {
        name: "deep-cuts",
        about: "a test switch",
        owner: "tests",
        area: "search",
    };
    const KNOWN: &[&Flag] = &[&DEEP_CUTS];

    #[test]
    fn a_switch_is_off_unless_named() -> Result<(), String> {
        assert!(!parse_in("", KNOWN)?.on(&DEEP_CUTS));
        let on = parse_in(" deep-cuts ,", KNOWN)?;
        assert!(on.on(&DEEP_CUTS));
        assert_eq!(on.names().collect::<Vec<_>>(), ["deep-cuts"]);
        Ok(())
    }

    #[test]
    fn a_finished_switch_is_still_accepted_and_turns_nothing_on() -> Result<(), String> {
        assert_eq!(
            parse_in("personal-search, deep-cuts", KNOWN)?
                .names()
                .collect::<Vec<_>>(),
            ["deep-cuts"]
        );
        Ok(())
    }

    #[test]
    fn a_name_that_is_not_a_switch_is_refused() {
        let err = parse_in("deep-cuts,deepcuts", KNOWN).err().unwrap_or_default();
        assert!(err.contains("\"deepcuts\"") && err.contains("deep-cuts"), "{err:?}");
    }

    /// The release areas' ids (ADR-0098), one source for the switches and the release draft.
    fn area_ids() -> Vec<&'static str> {
        include_str!("../../../scripts/release-areas.tsv")
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .filter_map(|l| l.split('\t').next())
            .filter(|id| *id != "-")
            .collect()
    }

    #[test]
    fn every_switch_has_a_unique_kebab_case_name_and_an_owner() {
        let mut seen = BTreeSet::new();
        for flag in FLAGS {
            assert!(
                !flag.name.is_empty()
                    && flag
                        .name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{:?} is not kebab-case",
                flag.name
            );
            assert!(
                !flag.about.is_empty() && !flag.owner.is_empty(),
                "{} needs about and owner",
                flag.name
            );
            assert!(seen.insert(flag.name), "{} is listed twice", flag.name);
            assert!(
                area_ids().contains(&flag.area),
                "{}'s area {:?} isn't in scripts/release-areas.tsv",
                flag.name,
                flag.area
            );
        }
    }
}
