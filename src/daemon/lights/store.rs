use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::history::History;
use super::state::{Offsets, Scene};
use crate::color::Color;
use crate::setting::{Period, Setting};
use crate::zone::Zone;

/// The contents of the state file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Saved {
    pub(crate) scene: Scene,
    /// The total time that the effects were paused since the machine booted.
    pub(crate) paused: Duration,
    /// The offsets of the periods in the scene.
    pub(crate) offsets: Offsets,
    pub(crate) history: History,
}

/// A period's offset in the state file.
#[derive(Debug, Serialize, Deserialize)]
struct SavedOffset {
    period: Period,
    offset: f64,
}

/// The history in the state file. `S` is a list of scenes.
#[derive(Debug, Serialize, Deserialize)]
struct SavedHistory<S> {
    past: S,
    future: S,
}

/// The state file, which stores the scene, the timing of its effects, and the history across
/// restarts. It contains each zone's setting under the zone's name.
#[derive(Debug)]
pub(crate) struct Store {
    path: PathBuf,
}

impl Store {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Store { path: path.into() }
    }

    /// Reads the state file. A zone is set to `default_color` if it is missing from the file or its
    /// setting is invalid. A scene in the history is skipped if any of its settings is invalid.
    pub(crate) fn load(&self, default_color: Color, undo_depth: NonZeroUsize) -> Saved {
        let mut loaded = Saved {
            scene: Scene::filled(&Setting::Color(default_color)),
            paused: Duration::ZERO,
            offsets: Offsets::new(),
            history: History::new(undo_depth),
        };
        let saved: Value =
            match fs::read_to_string(&self.path).map(|text| serde_json::from_str(&text)) {
                Ok(Ok(saved)) => saved,
                Ok(Err(error)) => {
                    log::warn!("can't read {}: {error}", self.path.display());
                    return loaded;
                }
                Err(_) => return loaded,
            };
        for zone in Zone::ALL {
            if let Some(setting) = saved
                .get(zone.name())
                .and_then(|setting| Setting::deserialize(setting).ok())
            {
                loaded.scene[zone] = setting;
            }
        }
        if let Some(paused) = saved
            .get("paused")
            .and_then(Value::as_f64)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        {
            loaded.paused = paused;
        }
        if let Some(offsets) = saved
            .get("offsets")
            .and_then(|offsets| Vec::<SavedOffset>::deserialize(offsets).ok())
        {
            loaded.offsets = offsets
                .into_iter()
                .map(|saved| (saved.period, saved.offset))
                .collect();
        }
        if let Some(history) = saved
            .get("history")
            .and_then(|history| SavedHistory::<Vec<Value>>::deserialize(history).ok())
        {
            loaded.history = History::restored(
                undo_depth,
                valid_scenes(&history.past),
                valid_scenes(&history.future),
            );
        }
        loaded
    }

    /// Writes `saved` to the state file atomically.
    pub(crate) fn save(&self, saved: &Saved) -> io::Result<()> {
        let mut contents = Map::new();
        for (zone, setting) in saved.scene.iter() {
            contents.insert(zone.name().to_owned(), serde_json::to_value(setting)?);
        }
        contents.insert("paused".to_owned(), saved.paused.as_secs_f64().into());
        let offsets: Vec<SavedOffset> = saved
            .offsets
            .iter()
            .map(|(&period, &offset)| SavedOffset { period, offset })
            .collect();
        contents.insert("offsets".to_owned(), serde_json::to_value(offsets)?);
        let history = SavedHistory {
            past: saved.history.past(),
            future: saved.history.future(),
        };
        contents.insert("history".to_owned(), serde_json::to_value(history)?);

        if let Some(directory) = self.path.parent() {
            fs::create_dir_all(directory)?;
        }
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        fs::write(&temporary, Value::Object(contents).to_string())?;
        fs::rename(&temporary, &self.path)
    }
}

fn valid_scenes(scenes: &[Value]) -> impl Iterator<Item = Scene> {
    scenes
        .iter()
        .filter_map(|scene| Scene::deserialize(scene).ok())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;
    use crate::testing::Rig;

    const DEPTH: NonZeroUsize = NonZeroUsize::new(100).unwrap();

    struct Fixture {
        // The directory is deleted when this is dropped, so it must live as long as the store.
        _directory: tempfile::TempDir,
        store: Store,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::new(directory.path().join("state").join("state.json"));
            Fixture {
                _directory: directory,
                store,
            }
        }

        fn holding(contents: &Value) -> Self {
            let saved = Fixture::new();
            fs::create_dir_all(saved.store.path.parent().unwrap()).unwrap();
            fs::write(&saved.store.path, contents.to_string()).unwrap();
            saved
        }

        fn save(&self, rig: &Rig) {
            self.store
                .save(&Saved {
                    scene: rig.state.scene().clone(),
                    paused: Duration::ZERO,
                    offsets: rig.state.scene_offsets(),
                    history: rig.state.history().clone(),
                })
                .unwrap();
        }

        fn contents(&self) -> Value {
            serde_json::from_str(&fs::read_to_string(&self.store.path).unwrap()).unwrap()
        }

        /// Loads the scene, and returns each zone's setting in the color dialog's syntax.
        fn load(&self) -> [String; 4] {
            let scene = self.store.load(Color::WHITE, DEPTH).scene;
            Zone::ALL.map(|zone| crate::text::describe(&scene[zone]))
        }
    }

    #[test]
    fn each_zone_is_saved_under_its_name() {
        let saved = Fixture::new();
        let mut rig = Rig::new();
        rig.kbdrgb("zones 112233 445566 778899 AABBCC");
        saved.save(&rig);
        assert_eq!(
            saved.contents(),
            json!({
                "left": {"Color": "112233"},
                "center": {"Color": "445566"},
                "right": {"Color": "778899"},
                "extra": {"Color": "AABBCC"},
                "paused": 0.0,
                "offsets": [],
                "history": {
                    "past": [[
                        {"Color": "FFFFFF"},
                        {"Color": "FFFFFF"},
                        {"Color": "FFFFFF"},
                        {"Color": "FFFFFF"}
                    ]],
                    "future": []
                }
            })
        );
        assert_eq!(saved.load(), ["112233", "445566", "778899", "AABBCC"]);
    }

    #[rstest]
    #[case("cycle -z left -t 2 AA00AA 00FF00", "AA00AA 00FF00 2")]
    #[case("cycle -z left -e ease-in AA00AA 00FF00", "AA00AA 00FF00 1 ease-in")]
    #[case(
        "cycle -z left FF0000 FFFF00:ease-in 0000FF:0.9,0,0.1,1",
        "FF0000 FFFF00:ease-in 0000FF:0.9,0,0.1,1 1"
    )]
    #[case("rainbow -z left -t 0.3", "rainbow 0.3")]
    #[case("rainbow -z left -e ease-out", "rainbow 0.6 ease-out")]
    #[case("pulse -z left 00FFAA", "pulse 00FFAA 0.5")]
    #[case("pulse -z left -t 2 -e ease 00FFAA", "pulse 00FFAA 2 ease")]
    fn an_effect_loads_as_the_effect_that_was_saved(#[case] command: &str, #[case] text: &str) {
        let saved = Fixture::new();
        let mut rig = Rig::new();
        rig.kbdrgb(command);
        saved.save(&rig);
        assert_eq!(saved.load()[0], text);
    }

    #[test]
    fn a_timed_effect_is_not_saved() {
        let saved = Fixture::new();
        let mut rig = Rig::new();
        rig.kbdrgb("pulse -z extra -d 3 00FF88");
        saved.save(&rig);
        assert_eq!(saved.contents()["extra"], json!({"Color": "FFFFFF"}));
    }

    #[test]
    fn the_pause_and_the_offsets_load_as_they_were_saved() {
        let fixture = Fixture::new();
        let period = |seconds| Period::try_from(seconds).unwrap();
        let saved = Saved {
            scene: Scene::filled(&Setting::Color(Color::BLACK)),
            paused: Duration::from_millis(6750),
            offsets: Offsets::from([(period(0.8), -1234.5), (period(5.0), 0.25)]),
            history: History::new(DEPTH),
        };
        fixture.store.save(&saved).unwrap();
        assert_eq!(fixture.store.load(Color::WHITE, DEPTH), saved);
    }

    #[rstest]
    #[case(json!({}))]
    #[case(json!({"paused": -1.0, "offsets": {"1": 2}}))]
    #[case(json!({"paused": "long", "offsets": [{"period": 0, "offset": 1.0}]}))]
    fn a_missing_or_invalid_pause_or_offset_is_zero(#[case] mut contents: Value) {
        contents["left"] = json!({"Color": "112233"});
        let saved = Fixture::holding(&contents);
        assert_eq!(saved.load()[0], "112233");
        let loaded = saved.store.load(Color::WHITE, DEPTH);
        assert_eq!(loaded.paused, Duration::ZERO);
        assert_eq!(loaded.offsets, Offsets::new());
    }

    #[test]
    fn the_history_loads_as_it_was_saved() {
        let fixture = Fixture::new();
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -t 2 AA00AA 00FF00");
        rig.kbdrgb("rainbow -z left");
        rig.kbdrgb("color 112233");
        rig.state.undo(rig.now);
        fixture.save(&rig);
        let loaded = fixture.store.load(Color::WHITE, DEPTH).history;
        assert_eq!(loaded.to_string(), "2 to undo, 1 to redo");
        assert_eq!(&loaded, rig.state.history());
    }

    #[test]
    fn a_lower_undo_depth_drops_the_oldest_scenes() {
        let fixture = Fixture::new();
        let mut rig = Rig::new();
        for color in ["111111", "222222", "333333"] {
            rig.kbdrgb(&format!("color {color}"));
        }
        fixture.save(&rig);
        let depth = NonZeroUsize::new(1).unwrap();
        let history = fixture.store.load(Color::WHITE, depth).history;
        let newest = Scene::filled(&Setting::Color("222222".parse().unwrap()));
        assert_eq!(history.past(), &[newest]);
    }

    #[test]
    fn an_invalid_scene_in_the_history_is_skipped() {
        let scene = |color: &str| json!(vec![json!({"Color": color}); 4]);
        let mut one_bad_zone = scene("222222");
        one_bad_zone[2] = json!({"Blink": "222222"});
        let saved = Fixture::holding(&json!({"history": {
            "past": [scene("111111"), one_bad_zone, [{"Color": "222222"}], 5, scene("333333")],
            "future": [scene("444444")]
        }}));
        let history = saved.store.load(Color::WHITE, DEPTH).history;
        let solid = |color: &str| Scene::filled(&Setting::Color(color.parse().unwrap()));
        assert_eq!(history.past(), &[solid("111111"), solid("333333")]);
        assert_eq!(history.future(), &[solid("444444")]);
    }

    #[rstest]
    #[case(json!({}))]
    #[case(json!({"history": []}))]
    #[case(json!({"history": {"past": "red", "future": []}}))]
    fn a_missing_or_invalid_history_is_empty(#[case] mut contents: Value) {
        contents["left"] = json!({"Color": "112233"});
        let saved = Fixture::holding(&contents);
        assert_eq!(saved.load()[0], "112233");
        let loaded = saved.store.load(Color::WHITE, DEPTH);
        assert_eq!(loaded.history, History::new(DEPTH));
    }

    #[test]
    fn a_missing_file_gives_a_white_keyboard() {
        assert_eq!(Fixture::new().load(), ["FFFFFF"; 4]);
    }

    #[test]
    fn a_file_that_is_not_json_gives_a_white_keyboard() {
        let saved = Fixture::new();
        fs::create_dir_all(saved.store.path.parent().unwrap()).unwrap();
        fs::write(&saved.store.path, "{\"left\": ").unwrap();
        assert_eq!(saved.load(), ["FFFFFF"; 4]);
    }

    #[test]
    fn a_zone_that_the_file_does_not_have_is_white() {
        let saved = Fixture::holding(&json!({"left": {"Color": "112233"}}));
        assert_eq!(saved.load(), ["112233", "FFFFFF", "FFFFFF", "FFFFFF"]);
    }

    #[rstest]
    #[case(json!("112233"))]
    #[case(json!({"Color": "zzz"}))]
    #[case(json!({"Effect": {"pattern": {"Cycle": [{"color": "AA00AA", "curve": "linear"}]}, "period": 1.0}}))]
    #[case(json!({"Effect": {"pattern": {"Rainbow": {"ease": "linear"}}, "period": 0}}))]
    #[case(json!({"Effect": {"pattern": {"Pulse": {"color": "AA00AA", "ease": "wobbly"}}, "period": 1.0}}))]
    #[case(json!({"Blink": "AA00AA"}))]
    fn a_zone_that_cannot_be_read_is_white_and_the_others_still_load(#[case] setting: Value) {
        let saved = Fixture::holding(&json!({"left": setting, "center": {"Color": "123456"}}));
        assert_eq!(saved.load(), ["FFFFFF", "123456", "FFFFFF", "FFFFFF"]);
    }

    #[test]
    fn saving_replaces_the_file_and_leaves_no_temporary_file() {
        let saved = Fixture::new();
        let mut rig = Rig::new();
        rig.kbdrgb("color 111111");
        saved.save(&rig);
        rig.kbdrgb("color 222222");
        saved.save(&rig);
        assert_eq!(saved.load(), ["222222"; 4]);
        let files: Vec<_> = fs::read_dir(saved.store.path.parent().unwrap())
            .unwrap()
            .collect();
        assert_eq!(files.len(), 1);
    }
}
