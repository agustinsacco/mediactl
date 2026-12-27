//! Changes to the config that leave every other byte as the user wrote it.

use std::path::{Path, PathBuf};

use serde_json::Value;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike};

use super::app::{App, Field};
use super::config::{self, Config};
use super::error::{Error, Result};
use super::files::{self, ConfigLock};
use super::secret::SecretRef;

const NEW_CONFIG: &str = "# mediactl configuration. Keep secrets out of it: use references, or `mediactl secret set`.\nversion = 1\n";

pub struct ConfigEditor {
    path: PathBuf,
    /// `None` when there is no file yet.
    before: Option<String>,
    document: DocumentMut,
}

impl ConfigEditor {
    pub fn open(path: &Path) -> Result<Self> {
        // `load` checks who can change the file, and that the content is valid.
        config::load(path)?;
        let before = files::read_trusted(path)?.map(|file| file.text);
        let document = before
            .as_deref()
            .unwrap_or(NEW_CONFIG)
            .parse()
            .map_err(|_| Error::not_configured(format!("{} is not valid TOML", path.display())))?;
        Ok(Self {
            path: path.to_owned(),
            before,
            document,
        })
    }

    /// Adds a service, or changes the address of one.
    pub fn set_service(&mut self, name: &str, app: App, url: &str) -> Result<()> {
        let services = self
            .document
            .entry("services")
            .or_insert_with(|| {
                let mut table = Table::new();
                // Without this, an empty `[services]` line would be written.
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_like_mut()
            .ok_or_else(|| Error::not_configured("services in the config is not a table"))?;
        if !services.contains_key(name) {
            services.insert(name, Item::Table(Table::new()));
        }
        let service = table_in(services, name)?;
        set(service, "url", url.into());
        if App::from_service_name(name) != Some(app) && !service.contains_key("type") {
            set(service, "type", app.as_str().into());
        }
        Ok(())
    }

    pub fn set_secret(&mut self, name: &str, field: Field, reference: &SecretRef) -> Result<()> {
        let value = reference
            .to_value()
            .as_ref()
            .and_then(toml_value)
            .ok_or_else(|| {
                Error::internal("only a secret reference can be written to the config")
            })?;
        set(self.service(name)?, field.as_str(), value);
        Ok(())
    }

    /// `logs = { docker = "name" }`
    pub fn set_logs(&mut self, name: &str, source: &Value) -> Result<()> {
        let value = toml_value(source)
            .ok_or_else(|| Error::internal("a log source has a value that TOML can't hold"))?;
        set(self.service(name)?, "logs", value);
        Ok(())
    }

    fn service(&mut self, name: &str) -> Result<&mut dyn TableLike> {
        let services = self
            .document
            .get_mut("services")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| Error::not_configured("There are no services in the config"))?;
        table_in(services, name)
    }

    /// The config as it would be after `save`.
    pub fn result(&self) -> Result<Config> {
        config::parse(&self.document.to_string(), &self.path)
    }

    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.before.as_deref().unwrap_or(NEW_CONFIG) != self.document.to_string()
    }

    /// Writes the file when something changed. The lock must be older than this editor.
    pub fn save(&self, _lock: &ConfigLock) -> Result<bool> {
        if !self.is_changed() {
            return Ok(false);
        }
        self.result()?;
        files::write_atomic(&self.path, self.document.to_string().as_bytes())?;
        Ok(true)
    }
}

fn table_in<'t>(parent: &'t mut dyn TableLike, name: &str) -> Result<&'t mut dyn TableLike> {
    parent
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| Error::not_configured(format!("There is no service {name} in the config")))
}

/// Keeps the comment behind a value that is replaced.
fn set(table: &mut dyn TableLike, key: &str, mut value: toml_edit::Value) {
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    table.insert(key, Item::Value(value));
}

fn toml_value(value: &Value) -> Option<toml_edit::Value> {
    match value {
        Value::String(text) => Some(text.as_str().into()),
        Value::Array(items) => Some(
            items
                .iter()
                .map(toml_value)
                .collect::<Option<Array>>()?
                .into(),
        ),
        Value::Object(fields) => {
            let table: Option<InlineTable> = fields
                .iter()
                .map(|(key, item)| Some((key.as_str(), toml_value(item)?)))
                .collect();
            Some(table?.into())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use tempfile::TempDir;

    fn scratch(text: Option<&str>) -> (TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("config.toml");
        if let Some(text) = text {
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        (directory, path)
    }

    fn save(editor: &ConfigEditor, path: &Path) -> bool {
        editor.save(&ConfigLock::acquire(path).unwrap()).unwrap()
    }

    #[test]
    fn a_new_config_has_only_what_was_added() {
        let (_directory, path) = scratch(None);
        let mut editor = ConfigEditor::open(&path).unwrap();
        assert!(!editor.is_changed());
        editor
            .set_service("films", App::Radarr, "http://192.0.2.1:7878")
            .unwrap();
        let reference =
            SecretRef::from_flag(r#"{"command":["op","read"],"match":"a\"b"}"#).unwrap();
        editor
            .set_secret("films", Field::ApiKey, &reference)
            .unwrap();
        editor
            .set_logs("films", &json!({"docker": "films"}))
            .unwrap();
        assert!(save(&editor, &path));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(NEW_CONFIG));
        assert!(!text.contains("[services]\n"), "{text}");
        let config = config::load(&path).unwrap().unwrap();
        let service = config.service("films").unwrap();
        assert_eq!(service.app, App::Radarr);
        assert_eq!(service.secrets[&Field::ApiKey], reference);
        assert!(
            !save(&ConfigEditor::open(&path).unwrap(), &path),
            "nothing to write"
        );
    }

    #[test]
    fn comments_and_formatting_stay() {
        let text = "# top\nversion   = 1 # one\n\n[services.radarr] # main\nurl = 'http://a' # address\n\n  # indented\n[checks.nas]\ncommand = [ \"x\" , 'y' ]\n# end\n";
        let (_directory, path) = scratch(Some(text));
        let mut editor = ConfigEditor::open(&path).unwrap();
        editor
            .set_service("radarr", App::Radarr, "http://b")
            .unwrap();
        assert!(save(&editor, &path));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("'http://a'", "\"http://b\"")
        );
    }

    #[test]
    fn inline_and_dotted_services_can_grow() {
        for text in [
            "version = 1\nservices = { radarr = { url = \"http://a\" } }\n",
            "version = 1\nservices.radarr.url = \"http://a\"\n",
        ] {
            let (_directory, path) = scratch(Some(text));
            let mut editor = ConfigEditor::open(&path).unwrap();
            editor
                .set_service("sonarr", App::Sonarr, "http://b")
                .unwrap();
            let reference = SecretRef::from_flag("env:KEY").unwrap();
            editor
                .set_secret("radarr", Field::ApiKey, &reference)
                .unwrap();
            assert!(save(&editor, &path));
            let config = config::load(&path).unwrap().unwrap();
            assert_eq!(config.services().count(), 2, "{text}");
        }
    }

    proptest! {
        #[test]
        fn unrelated_text_is_kept(
            comment in "[ -~é]{0,30}",
            blank in "\n{0,3}",
            name in "[a-z]{1,8}",
        ) {
            let kept = format!("# {comment}\n{blank}[checks.{name}] # {comment}\ncommand = ['{name}']\n");
            let text = format!("version = 1\n{kept}");
            let (_directory, path) = scratch(Some(&text));
            let mut editor = ConfigEditor::open(&path).unwrap();
            editor.set_service("plex", App::Plex, "http://b").unwrap();
            save(&editor, &path);
            let after = fs::read_to_string(&path).unwrap();
            prop_assert!(after.contains(&kept), "{after}");
        }
    }
}
