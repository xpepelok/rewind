use serde_json::{Map, Value};

use crate::settings::Settings;

pub fn repair(raw: &[u8]) -> Option<Settings> {
    let value = serde_json::from_slice(raw).ok()?;
    let mended = mend(value, &|probe| {
        serde_json::from_value::<Settings>(probe).is_ok()
    })?;
    serde_json::from_value(mended).ok()
}

fn mend(value: Value, fits: &dyn Fn(Value) -> bool) -> Option<Value> {
    if fits(value.clone()) {
        return Some(value);
    }
    let mended = match value {
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .filter_map(|(name, entry)| {
                    let entry = mend(entry, &|probe| {
                        fits(Value::Object(Map::from_iter([(name.clone(), probe)])))
                    })?;
                    Some((name, entry))
                })
                .collect(),
        ),
        Value::Array(items) => mend_list(items, fits),
        _ => return None,
    };
    fits(mended.clone()).then_some(mended)
}

fn mend_list(items: Vec<Value>, fits: &dyn Fn(Value) -> bool) -> Value {
    let blank = [Value::Array(Vec::new()), Value::Object(Map::new())]
        .into_iter()
        .find(|blank| fits(Value::Array(vec![blank.clone(); items.len()])));
    let any_length = fits(Value::Array(Vec::new()));
    let Some(blank) = blank.filter(|_| !any_length) else {
        return items
            .into_iter()
            .filter_map(|item| mend(item, &|probe| fits(Value::Array(vec![probe]))))
            .collect();
    };
    let row = vec![blank.clone(); items.len()];
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            mend(item, &|probe| {
                let mut row = row.clone();
                row[index] = probe;
                fits(Value::Array(row))
            })
            .unwrap_or_else(|| blank.clone())
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::*;

    pub fn unusual() -> Settings {
        let video = Video {
            capture_desktop: false,
            window_only: true,
            replay_seconds: 1234,
            quality: Quality::Custom,
            resolution: Resolution::P1440,
            frame_rate: FrameRate::Auto,
            codec: Codec::Av1,
            custom_bitrate_mbps: 77,
        };
        let mut bindings = Bindings::default();
        bindings.set(
            Command::SaveReplay,
            Some(Hotkey::new(Modifiers::CTRL_ALT, 0x7A)),
        );
        bindings.set(Command::Screenshot, None);
        let layer = |filter: &str, amount: f32| FilterLayer {
            filter: filter.to_owned(),
            values: vec![FilterValue {
                control: 3,
                amounts: vec![Amount(amount), Amount(0.1)],
            }],
        };
        let mut filters = Filters {
            enabled: false,
            ..Filters::default()
        };
        filters.update("one.exe", |game| {
            game.active = Some(2);
            game.styles = [
                vec![layer("A.fx", 0.3)],
                vec![layer("B.fx", -1.7)],
                vec![layer("C.fx", 1.0)],
            ];
        });
        filters.update("two.exe", |game| game.active = Some(1));
        let mut highlights = Highlights {
            enabled: false,
            ..Highlights::default()
        };
        highlights.meet("one.exe", "Игра");
        highlights.configure(
            "one.exe",
            &[
                ("kill".to_owned(), "Убийство".to_owned(), true),
                ("win".to_owned(), "Победа".to_owned(), false),
            ],
        );
        highlights.toggle_game("one.exe");
        Settings {
            bindings,
            video: video.clone(),
            replay: ReplaySaving {
                choose_range: true,
                markers: true,
                before_mark: 11,
                after_mark: 22,
            },
            profiles: Profiles {
                enabled: true,
                games: vec![
                    GameProfile {
                        name: "One".to_owned(),
                        executable: "one.exe".to_owned(),
                        video: video.clone(),
                    },
                    GameProfile {
                        name: "Two".to_owned(),
                        executable: "two.exe".to_owned(),
                        video,
                    },
                ],
            },
            screenshots: Screenshots {
                custom: true,
                copy_on_select: true,
                save_on_select: true,
            },
            audio: Audio {
                system_volume: 40,
                mic_volume: 50,
                mic_boost: 60,
                mic_device: Some("Mic \"1\"".to_owned()),
                mic_mode: MicMode::PushToTalk,
                tracks: Tracks::Separate,
            },
            interface: Interface {
                stats_items: StatsItems {
                    shown: vec![StatsItem::Clock, StatsItem::Low01, StatsItem::Fps],
                },
                stats_corner: Corner::BottomLeft,
                stats_x: 12,
                stats_y: 34,
                stats_layout: StatsLayout::Column,
                stats_opacity: 56,
                stats_font_size: FontSize::Large,
                stats_font_color: FontColor::Yellow,
                recording_indicator: Corner::Off,
                replay_indicator: Corner::TopLeft,
                mic_indicator: Corner::TopRight,
                theme: Theme::Ruby,
            },
            notifications: Notifications {
                enabled: false,
                overlay_toggled: false,
                recording_saved: false,
                replay_saved: false,
                screenshot_saved: false,
                replay_toggled: false,
                recording_started: false,
            },
            captured: Captured {
                enabled: false,
                panel: false,
                notifications: false,
                indicators: false,
                stats: false,
            },
            files: Files {
                gallery: PathBuf::from("D:\\Видео"),
                temp: PathBuf::from("D:\\Temp"),
                disk_limit: true,
                disk_limit_gb: 321,
            },
            youtube: YouTube {
                specs: Specs {
                    enabled: true,
                    gpu: false,
                    cpu: false,
                    memory: false,
                    display: false,
                    system: false,
                },
                offer_upload: true,
                upload_mode: UploadMode::Direct,
                upload_privacy: UploadPrivacy::Private,
            },
            sharing: Sharing {
                host: ShareHost::Pixhost,
                quick: QuickShare::Telegram,
                copy_seconds: 99,
            },
            gallery: Gallery {
                sort: GallerySort::Longest,
                kind: GalleryKind::Replays,
                game: Some("Игра".to_owned()),
            },
            filters,
            highlights,
            replay_enabled: true,
            stats_visible: true,
            imported_nvidia: true,
            choose_screen: true,
            verbose_logging: true,
        }
    }

    fn mended(value: &Value) -> Settings {
        assert!(serde_json::from_value::<Settings>(value.clone()).is_err());
        repair(&serde_json::to_vec(value).unwrap()).unwrap()
    }

    fn leaves(value: &Value, path: &str, found: &mut Vec<String>) {
        match value {
            Value::Object(entries) => {
                for (name, entry) in entries {
                    leaves(entry, &format!("{path}/{name}"), found);
                }
            }
            Value::Array(_) => {}
            _ => found.push(path.to_owned()),
        }
    }

    #[test]
    fn valid_settings_come_back_unchanged() {
        for settings in [unusual(), Settings::default()] {
            let raw = serde_json::to_vec_pretty(&settings).unwrap();
            assert_eq!(repair(&raw), Some(settings));
        }
    }

    #[test]
    fn a_wrong_value_resets_only_its_own_field() {
        let whole = serde_json::to_value(unusual()).unwrap();
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        let mut paths = Vec::new();
        leaves(&whole, "", &mut paths);
        paths.retain(|path| {
            ["/bindings", "/filters/games", "/highlights/games"]
                .iter()
                .all(|dynamic| !path.starts_with(dynamic))
        });
        assert!(paths.len() > 60);
        for path in paths {
            let mut broken = whole.clone();
            *broken.pointer_mut(&path).unwrap() = json!({"unexpected": 1});
            let mut expected = whole.clone();
            *expected.pointer_mut(&path).unwrap() = defaults.pointer(&path).unwrap().clone();
            let loaded = repair(&serde_json::to_vec(&broken).unwrap()).unwrap();
            assert_eq!(serde_json::to_value(loaded).unwrap(), expected, "{path}");
        }
    }

    #[test]
    fn an_unknown_value_from_a_newer_version_costs_only_itself() {
        let mut value = serde_json::to_value(unusual()).unwrap();
        value["interface"]["stats_items"]["shown"] = json!(["Clock", "Ping", 7, "Fps"]);
        value["interface"]["stats_corner"] = json!("Middle");
        value["bindings"]["Teleport"] = json!({"modifiers": Modifiers::ALT, "key": 65});
        value["bindings"]["Dance"] = Value::Null;
        value["profiles"]["games"][1]["video"]["codec"] = json!("Vvc");
        value["audio"]["system_volume"] = json!(300);
        let mut expected = unusual();
        expected.interface.stats_items.shown = vec![StatsItem::Clock, StatsItem::Fps];
        expected.interface.stats_corner = Corner::default();
        expected.profiles.games[1].video.codec = Codec::default();
        expected.audio.system_volume = VOLUME_MAX;
        assert_eq!(mended(&value), expected);
    }

    #[test]
    fn a_broken_binding_returns_to_its_default_key() {
        let mut value = serde_json::to_value(unusual()).unwrap();
        value["bindings"]["SaveReplay"]["key"] = json!("F11");
        let loaded = mended(&value);
        assert_eq!(
            loaded.bindings.get(Command::SaveReplay),
            Some(Command::SaveReplay.default_hotkey())
        );
        assert_eq!(loaded.bindings.get(Command::Screenshot), None);
        assert_eq!(loaded.video, unusual().video);
    }

    #[test]
    fn a_broken_style_keeps_its_neighbours_in_their_slots() {
        let mut value = serde_json::to_value(unusual()).unwrap();
        value["filters"]["games"]["one.exe"]["styles"][1] = json!("gone");
        value["filters"]["games"]["two.exe"] = json!(5);
        let loaded = mended(&value);
        let before = unusual();
        let game = loaded.filters.game("one.exe").unwrap();
        let old = before.filters.game("one.exe").unwrap();
        assert_eq!(game.active, Some(2));
        assert_eq!(game.styles[0], old.styles[0]);
        assert!(game.styles[1].is_empty());
        assert_eq!(game.styles[2], old.styles[2]);
        assert!(loaded.filters.game("two.exe").is_none());
        assert_eq!(loaded.highlights, before.highlights);
    }

    #[test]
    fn a_section_of_the_wrong_type_returns_to_its_defaults() {
        let mut value = serde_json::to_value(unusual()).unwrap();
        value["video"] = json!("fast");
        let expected = Settings {
            video: Video::default(),
            ..unusual()
        };
        assert_eq!(mended(&value), expected);
    }

    #[test]
    fn what_is_not_a_settings_object_is_not_repaired() {
        assert_eq!(repair(b"{not json"), None);
        assert_eq!(repair(b""), None);
        assert_eq!(repair(b"5"), None);
    }
}
