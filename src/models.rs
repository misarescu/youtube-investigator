//! Download a pinned speech model for the worker. Only the operator's
//! `models fetch` command runs this. The worker and every server stay offline.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

pub struct ModelFile {
    pub name: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// One CTranslate2 conversion at a fixed commit, so the digests cannot drift.
pub struct Model {
    pub name: &'static str,
    pub repo: &'static str,
    pub revision: &'static str,
    pub license: &'static str,
    pub about: &'static str,
    pub files: &'static [ModelFile],
}

const fn file(name: &'static str, sha256: &'static str, bytes: u64) -> ModelFile {
    ModelFile {
        name,
        sha256,
        bytes,
    }
}

pub const MODELS: &[Model] = &[
    Model {
        name: "large-v3",
        repo: "Systran/faster-whisper-large-v3",
        revision: "edaa852ec7e145841d8ffdb056a99866b5f0a478",
        license: "MIT",
        about: "Most accurate, and the recommended model for Romanian. Slowest on a CPU.",
        files: &[
            file(
                "model.bin",
                "69f74147e3334731bc3a76048724833325d2ec74642fb52620eda87352e3d4f1",
                3_087_284_237,
            ),
            file(
                "config.json",
                "a9306624f5ec14270a014b647e5c316b6e03a662c369758d1b90697a7b0655b9",
                2_394,
            ),
            file(
                "preprocessor_config.json",
                "7ccc62c6f2765af1f3b46c00c9b5894426835a05021c8b9c01eecb6dfb542711",
                340,
            ),
            file(
                "tokenizer.json",
                "6d8cbd7cd0d8d5815e478dac67b85a26bbe77c1f5e0c6d76d1ce2abc0e5f21ca",
                2_480_617,
            ),
            file(
                "vocabulary.json",
                "c69260f2ab26d659b7c398f9a2b2b48ed0df16c3b47d7326782fd9cba71690c1",
                1_068_114,
            ),
        ],
    },
    Model {
        name: "large-v3-turbo",
        repo: "dropbox-dash/faster-whisper-large-v3-turbo",
        revision: "0a363e9161cbc7ed1431c9597a8ceaf0c4f78fcf",
        license: "MIT",
        about: "Several times faster than large-v3 and close to it in accuracy. A good CPU default.",
        files: &[
            file(
                "model.bin",
                "e76620f83d5f5b69efd3d87e3dc180c1bd21df9fbebacfd4335e5e1efcc018da",
                1_617_884_929,
            ),
            file(
                "config.json",
                "b0253ea6c0d3bea6b1e19e91a02acfd3b53f4467362efcb5a3e6b16c9b3a9b7e",
                2_263,
            ),
            file(
                "preprocessor_config.json",
                "7ccc62c6f2765af1f3b46c00c9b5894426835a05021c8b9c01eecb6dfb542711",
                340,
            ),
            file(
                "tokenizer.json",
                "297b13372ac43916285644fb9687add3cc62ee2a1adb60da3dc25cc94c1871fd",
                2_710_337,
            ),
            file(
                "vocabulary.json",
                "c69260f2ab26d659b7c398f9a2b2b48ed0df16c3b47d7326782fd9cba71690c1",
                1_068_114,
            ),
        ],
    },
    Model {
        name: "tiny",
        repo: "Systran/faster-whisper-tiny",
        revision: "d90ca5fe260221311c53c58e660288d3deb8d356",
        license: "MIT",
        about: "A 75 MB model for checking that the worker runs. Too inaccurate for evidence.",
        files: &[
            file(
                "model.bin",
                "dcb76c6586fc06cbdac6dd21f14cfd129cc4cdd9dce19bf4ffa62e59cbe6e6d1",
                75_538_270,
            ),
            file(
                "config.json",
                "a73a28cdfe1c43ccc7202fa333d1f89c202477271407ae9a7f19afa52039cac8",
                2_249,
            ),
            file(
                "tokenizer.json",
                "fb7b63191e9bb045082c79fd742a3106a12c99513ab30df4a0d47fa6cb6fd0ab",
                2_203_239,
            ),
            file(
                "vocabulary.txt",
                "34ce3fe1c5041027b3f8d42912270993f986dbc4bb34cf27f951e34a1e453913",
                459_861,
            ),
        ],
    },
];

/// Where the bytes of one pinned file come from. Tests supply memory.
pub trait Origin {
    fn open(&self, url: &str) -> Result<Box<dyn Read>>;
}

/// The model host over HTTPS, redirects to its HTTPS storage included.
pub struct Hub(Client);

impl Hub {
    pub fn new() -> Result<Self> {
        crate::http::blocking_client_builder()
            .https_only(true)
            .redirect(Policy::limited(5))
            .connect_timeout(Duration::from_secs(30))
            // A model takes longer than any fixed total. A dead peer still ends the read.
            .timeout(None)
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(concat!("yt-investigator/", env!("CARGO_PKG_VERSION")))
            .build()
            .map(Self)
            .map_err(|_| Error::runtime("Cannot start the download client"))
    }
}

impl Origin for Hub {
    fn open(&self, url: &str) -> Result<Box<dyn Read>> {
        let reply = self
            .0
            .get(url)
            .send()
            .map_err(|_| Error::runtime("Model download failed. Check the network connection"))?;
        if !reply.status().is_success() {
            return Err(Error::runtime(format!(
                "Model download failed: the host answered {}",
                reply.status().as_u16()
            )));
        }
        Ok(Box::new(reply))
    }
}

pub fn list() -> Value {
    let models: Vec<Value> = MODELS
        .iter()
        .map(|model| {
            json!({
                "name": model.name,
                "repo": model.repo,
                "revision": model.revision,
                "license": model.license,
                "bytes": model.files.iter().map(|part| part.bytes).sum::<u64>(),
                "about": model.about,
            })
        })
        .collect();
    // The text recognition models are not downloaded. They arrive inside the
    // engine's package, which the dependency lock pins by hash.
    let ocr = crate::jobs::ocr::MODELS;
    json!({
        "models": models,
        "text_recognition": {
            "engine": crate::jobs::ocr::ENGINE,
            "version": crate::jobs::ocr::ENGINE_VERSION,
            "model": crate::jobs::ocr::MODEL,
            "source": crate::jobs::ocr::MODEL_SOURCE,
            "license": crate::jobs::ocr::MODEL_LICENSE,
            "revision": crate::jobs::ocr::model_revision(),
            "bytes": ocr.iter().map(|part| part.bytes).sum::<u64>(),
            "files": ocr,
            "installed_by": "locks/media.txt",
        },
    })
}

fn measure(path: &Path) -> io::Result<(u64, String)> {
    let mut input = File::open(path)?;
    let mut digest = Sha256::new();
    let bytes = io::copy(&mut input, &mut digest)?;
    Ok((bytes, hex::encode(digest.finalize())))
}

/// Copy one file to `part`, stopping at the pinned size and checking the digest.
fn download(
    origin: &dyn Origin,
    url: &str,
    part: &Path,
    expected: &ModelFile,
    note: &mut dyn FnMut(&str),
) -> Result<()> {
    let unwritable = |_| Error::runtime("Cannot write to the model directory");
    let mismatch = || {
        Error::runtime(format!(
            "{} does not match its pinned SHA-256. Nothing was kept",
            expected.name
        ))
    };
    let mut input = origin.open(url)?;
    let mut output = File::create(part).map_err(unwritable)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let (mut total, mut reported) = (0u64, 0u64);
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|_| Error::runtime("Model download interrupted. Run the command again"))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > expected.bytes {
            return Err(mismatch());
        }
        digest.update(&buffer[..read]);
        output.write_all(&buffer[..read]).map_err(unwritable)?;
        let tenth = total * 10 / expected.bytes.max(1);
        if expected.bytes >= 50 << 20 && tenth > reported {
            reported = tenth;
            note(&format!("{} {}%", expected.name, tenth * 10));
        }
    }
    output.sync_all().map_err(unwritable)?;
    if total != expected.bytes || hex::encode(digest.finalize()) != expected.sha256 {
        return Err(mismatch());
    }
    Ok(())
}

fn fetch_model(
    model: &Model,
    root: &Path,
    origin: &dyn Origin,
    note: &mut dyn FnMut(&str),
) -> Result<Value> {
    let unwritable = |_| Error::runtime("Cannot write to the model directory");
    let dir = root.join(model.name);
    fs::create_dir_all(&dir).map_err(unwritable)?;
    let mut files = Vec::new();
    for expected in model.files {
        let target = dir.join(expected.name);
        let present = measure(&target)
            .is_ok_and(|(bytes, sha256)| bytes == expected.bytes && sha256 == expected.sha256);
        if !present {
            note(&format!(
                "Downloading {} ({} MB)",
                expected.name,
                expected.bytes.div_ceil(1 << 20)
            ));
            let part = dir.join(format!("{}.part", expected.name));
            let url = format!(
                "https://huggingface.co/{}/resolve/{}/{}",
                model.repo, model.revision, expected.name
            );
            let done = download(origin, &url, &part, expected, note)
                .and_then(|()| fs::rename(&part, &target).map_err(unwritable));
            if let Err(error) = done {
                let _ = fs::remove_file(&part);
                return Err(error);
            }
        }
        files.push(json!({
            "name": expected.name,
            "bytes": expected.bytes,
            "sha256": expected.sha256,
            "status": if present { "verified" } else { "downloaded" },
        }));
    }
    let path = fs::canonicalize(&dir).unwrap_or(dir);
    Ok(json!({
        "model": model.name,
        "repo": model.repo,
        "revision": model.revision,
        "license": model.license,
        "files": files,
        "whisper_model": path,
    }))
}

/// Download `name` into `root/name`, keeping files already there that verify.
/// The result names the directory to set as `WHISPER_MODEL`.
pub fn fetch(
    name: &str,
    root: &Path,
    origin: &dyn Origin,
    note: &mut dyn FnMut(&str),
) -> Result<Value> {
    let Some(model) = MODELS.iter().find(|model| model.name == name) else {
        let known: Vec<&str> = MODELS.iter().map(|model| model.name).collect();
        return Err(Error::validation(format!(
            "Unknown model. Choose one of: {}",
            known.join(", ")
        )));
    };
    fetch_model(model, root, origin, note)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    const SMALL: Model = Model {
        name: "small-test",
        repo: "example/model",
        revision: "0123456789abcdef0123456789abcdef01234567",
        license: "MIT",
        about: "synthetic",
        files: &[
            // sha256 of "synthetic weights" and of "{}"
            file(
                "model.bin",
                "42d789bffbaaa76e74e39e1af2a177443669b21da1e0d0ebefded6534e25678c",
                17,
            ),
            file(
                "config.json",
                "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
                2,
            ),
        ],
    };

    #[derive(Default)]
    struct Memory {
        bodies: HashMap<String, Vec<u8>>,
        opened: RefCell<Vec<String>>,
    }

    impl Origin for Memory {
        fn open(&self, url: &str) -> Result<Box<dyn Read>> {
            self.opened.borrow_mut().push(url.to_owned());
            match self.bodies.get(url) {
                Some(body) => Ok(Box::new(io::Cursor::new(body.clone()))),
                None => Err(Error::runtime("missing")),
            }
        }
    }

    fn url(name: &str) -> String {
        format!(
            "https://huggingface.co/example/model/resolve/{}/{name}",
            SMALL.revision
        )
    }

    fn memory(weights: &[u8]) -> Memory {
        let mut origin = Memory::default();
        origin.bodies.insert(url("model.bin"), weights.to_vec());
        origin.bodies.insert(url("config.json"), b"{}".to_vec());
        origin
    }

    #[test]
    fn fetch_verifies_every_file_and_skips_what_is_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let model = SMALL;
        let origin = memory(b"synthetic weights");
        let mut notes = Vec::new();
        let first = fetch_model(&model, dir.path(), &origin, &mut |line| {
            notes.push(line.to_owned())
        })
        .unwrap();
        assert_eq!(first["files"][0]["status"], "downloaded");
        assert_eq!(first["files"][1]["status"], "downloaded");
        let root = dir.path().join("small-test");
        assert_eq!(fs::read(root.join("model.bin")).unwrap(), b"synthetic weights");
        assert_eq!(
            first["whisper_model"],
            json!(fs::canonicalize(&root).unwrap())
        );
        assert_eq!(notes.len(), 2);

        // A second run reads nothing from the network.
        let quiet = Memory::default();
        let second = fetch_model(&model, dir.path(), &quiet, &mut |_| {}).unwrap();
        assert_eq!(second["files"][0]["status"], "verified");
        assert_eq!(second["files"][1]["status"], "verified");
        assert!(quiet.opened.borrow().is_empty());

        // A damaged file is fetched again, and only that file.
        fs::write(root.join("config.json"), b"{ }").unwrap();
        let third = fetch_model(&model, dir.path(), &origin, &mut |_| {}).unwrap();
        assert_eq!(third["files"][0]["status"], "verified");
        assert_eq!(third["files"][1]["status"], "downloaded");
        assert_eq!(origin.opened.borrow().len(), 3);
    }

    #[test]
    fn wrong_or_oversized_content_is_never_kept() {
        let model = SMALL;
        for body in [
            b"tampered weights!".to_vec(),
            b"short".to_vec(),
            vec![b'x'; 4 << 20],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let error = fetch_model(&model, dir.path(), &memory(&body), &mut |_| {})
                .unwrap_err()
                .to_string();
            assert!(error.contains("pinned SHA-256"), "{error}");
            let kept: Vec<_> = fs::read_dir(dir.path().join("small-test"))
                .unwrap()
                .collect();
            assert!(kept.is_empty());
        }
    }

    #[test]
    fn the_table_is_well_formed_and_unknown_names_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = fetch("../escape", dir.path(), &Memory::default(), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(error.contains("large-v3, large-v3-turbo, tiny"), "{error}");
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
        for model in MODELS {
            assert_eq!(model.revision.len(), 40);
            assert!(model.files.iter().any(|part| part.name == "model.bin"));
            assert!(model.files.iter().any(|part| part.name == "tokenizer.json"));
            for part in model.files {
                assert_eq!(part.sha256.len(), 64);
                assert!(part.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(part.bytes > 0 && !part.name.contains(['/', '\\']));
            }
        }
        assert_eq!(list()["models"].as_array().unwrap().len(), MODELS.len());
    }
}
