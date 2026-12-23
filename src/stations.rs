//! The list of internet radio stations, compatible with mumzic's `radios.json`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use url::Url;

use crate::types::{Station, UserError};

const MAX_STATIONS: usize = 500;
const MAX_TEXT_CHARS: usize = 200;
const MAX_URL_LENGTH: usize = 2000;

pub struct Stations {
    path: PathBuf,
    stations: Mutex<Vec<Station>>,
}

fn defaults() -> Vec<Station> {
    [
        (
            "SomaFM: Groove Salad",
            "https://ice1.somafm.com/groovesalad-128-mp3",
            "Ambient / Downtempo",
        ),
        (
            "SomaFM: Drone Zone",
            "https://ice1.somafm.com/dronezone-128-mp3",
            "Ambient / Space",
        ),
        (
            "SomaFM: DEF CON Radio",
            "https://ice1.somafm.com/defcon-128-mp3",
            "Electronic",
        ),
        (
            "SomaFM: Space Station Soma",
            "https://ice1.somafm.com/spacestation-128-mp3",
            "Space / Electronica",
        ),
        ("Nightride FM", "https://stream.nightride.fm/nightride.m4a", "Synthwave"),
        (
            "Radio Paradise: Main Mix",
            "https://stream.radioparadise.com/aac-320",
            "Eclectic",
        ),
    ]
    .map(|(name, url, genre)| Station {
        id: slug(name),
        name: name.into(),
        url: url.into(),
        genre: genre.into(),
        use_ytdlp: false,
    })
    .into()
}

impl Stations {
    /// Loads `radios.json` inside of `dir`. The defaults are used if there is none, and only saved once they're changed.
    pub fn open(dir: &Path) -> anyhow::Result<Stations> {
        let path = dir.join("radios.json");
        let stations = match fs::read(&path) {
            Ok(content) => {
                let mut stations: Vec<Station> =
                    serde_json::from_slice(&content).with_context(|| format!("{} is damaged", path.display()))?;
                // It may have been written by hand
                for index in 0..stations.len() {
                    let (before, rest) = stations.split_at_mut(index);
                    if rest[0].id.is_empty() || before.iter().any(|station| station.id == rest[0].id) {
                        rest[0].id = unique_id(before, &rest[0].name);
                    }
                }
                stations
            }
            Err(error) if error.kind() == ErrorKind::NotFound => defaults(),
            Err(error) => return Err(error).with_context(|| format!("could not read {}", path.display())),
        };
        Ok(Stations {
            path,
            stations: Mutex::new(stations),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Station>> {
        self.stations.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn list(&self) -> Vec<Station> {
        self.lock().clone()
    }

    pub fn get(&self, id: &str) -> Option<Station> {
        self.lock().iter().find(|station| station.id == id).cloned()
    }

    /// Checks and saves a station, whose ID is replaced. Blocks.
    pub fn add(&self, station: Station) -> Result<Station, UserError> {
        let clean = |text: &str| -> String {
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            text.trim().chars().take(MAX_TEXT_CHARS).collect()
        };
        let mut station = Station {
            id: String::new(),
            name: clean(&station.name),
            genre: clean(&station.genre),
            url: station.url.trim().to_owned(),
            use_ytdlp: station.use_ytdlp,
        };
        if station.name.is_empty() {
            return Err(UserError::new("The station needs a name"));
        }
        let is_valid = Url::parse(&station.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
        if !is_valid || station.url.len() > MAX_URL_LENGTH {
            return Err(UserError::new("The address must begin with http:// or https://"));
        }
        let mut stations = self.lock();
        if stations.len() >= MAX_STATIONS {
            return Err(UserError::new("There are too many stations"));
        }
        station.id = unique_id(&stations, &station.name);
        let mut changed = stations.clone();
        changed.push(station.clone());
        self.save(&changed)?;
        *stations = changed;
        Ok(station)
    }

    /// Blocks.
    pub fn remove(&self, id: &str) -> Result<(), UserError> {
        let mut stations = self.lock();
        let mut changed = stations.clone();
        changed.retain(|station| station.id != id);
        if changed.len() == stations.len() {
            return Err(UserError::new("There is no such station"));
        }
        self.save(&changed)?;
        *stations = changed;
        Ok(())
    }

    fn save(&self, stations: &[Station]) -> Result<(), UserError> {
        self.try_save(stations).map_err(|error| {
            tracing::error!("saving {}: {error:#}", self.path.display());
            UserError::new("The stations could not be saved")
        })
    }

    fn try_save(&self, stations: &[Station]) -> anyhow::Result<()> {
        let directory = match self.path.parent() {
            Some(parent) if parent != Path::new("") => parent,
            _ => Path::new("."),
        };
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut file, stations)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}

fn slug(name: &str) -> String {
    let words = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty());
    let slug = words.collect::<Vec<_>>().join("-").to_ascii_lowercase();
    if slug.is_empty() { "station".into() } else { slug }
}

fn unique_id(stations: &[Station], name: &str) -> String {
    let slug = slug(name);
    let is_free = |id: &String| stations.iter().all(|station| station.id != *id);
    std::iter::once(slug.clone())
        .chain((2..).map(|number| format!("{slug}-{number}")))
        .find(is_free)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(name: &str, url: &str) -> Station {
        Station {
            name: name.into(),
            url: url.into(),
            ..Station::default()
        }
    }

    #[test]
    fn stations_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let stations = Stations::open(dir.path()).unwrap();
        assert_eq!(stations.list(), defaults());
        assert!(!dir.path().join("radios.json").exists());

        let first = stations.add(station(" My\n Radio! ", "http://a.example/")).unwrap();
        assert_eq!((first.id.as_str(), first.name.as_str()), ("my-radio", "My Radio!"));
        let second = stations.add(station("my radio", "http://b.example/")).unwrap();
        assert_eq!(second.id, "my-radio-2");
        stations.remove("nightride-fm").unwrap();
        assert!(stations.remove("nightride-fm").is_err());

        let again = Stations::open(dir.path()).unwrap();
        assert_eq!(again.list(), stations.list());
        assert_eq!(again.get("my-radio-2"), Some(second));
        assert_eq!(again.get("nightride-fm"), None);
        for invalid in [
            station("", "http://a.example"),
            station("a", "file:///etc/passwd"),
            station("a", "x"),
        ] {
            assert!(stations.add(invalid).is_err());
        }
    }

    #[test]
    fn reads_files_of_mumzic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("radios.json");
        let content = r#"[{"id":"a","name":"A","url":"http://a","genre":"G","use_ytdlp":true},{"id":"a","name":"B","url":"http://b"}]"#;
        fs::write(&path, content).unwrap();
        let stations = Stations::open(dir.path()).unwrap().list();
        assert!(stations[0].use_ytdlp && !stations[1].use_ytdlp);
        assert_eq!((stations[0].genre.as_str(), stations[1].id.as_str()), ("G", "b"));
        fs::write(&path, "[").unwrap();
        assert!(Stations::open(dir.path()).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "[");
    }
}
