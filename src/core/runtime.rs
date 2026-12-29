//! What a command gets: the environment, the config, the redactor, and a way to ask and to report.
//!
//! A command uses nothing else of the outside world, so a test can run it in its own process.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use url::Url;

use super::app::{App, Field};
use super::config::{self, Config, Service};
use super::error::{Error, ErrorKind, Result};
use super::files::{self, Env, read_limited};
use super::http::{HttpClient, HttpSettings, TrustRoots};
use super::output::{Format, Outcome};
use super::redact::Redactor;
use super::secret::{self, Secret, SecretRef, SecretSource};

/// A stored secret or a request body is far smaller.
const MAX_STDIN_BYTES: u64 = 16 << 20;

/// The outside world of one run. `main` fills it with the real one, a test with a fake one.
pub struct Host<'a> {
    pub env: Env,
    pub stdin: &'a mut (dyn Read + Send),
    pub stdout: &'a mut (dyn Write + Send),
    pub stderr: &'a mut (dyn Write + Send),
    pub stdin_is_terminal: bool,
    pub stdout_is_terminal: bool,
    pub stderr_is_terminal: bool,
    /// Asks for one line without echo. It must fail when the echo can't be turned off.
    pub read_hidden: &'a mut (dyn FnMut(&str) -> io::Result<String> + Send),
    pub now: &'a (dyn Fn() -> Timestamp + Sync),
    /// Waits this long. False when it was ended early, and the command should finish.
    pub pause: &'a (dyn Fn(Duration) -> bool + Sync),
    pub time_zone: TimeZone,
    /// Where discovery always tries the default ports.
    pub local_hosts: Vec<String>,
    /// The origin of plex.tv. It gets the Plex token, so nothing that a user or an app controls may change it.
    pub plex_tv: String,
}

pub struct Runtime<'h> {
    pub env: Env,
    pub redactor: Redactor,
    pub format: Format,
    /// Somebody can answer a question.
    pub interactive: bool,
    pub time_zone: TimeZone,
    pub local_hosts: Vec<String>,
    /// For `http_to`.
    pub plex_tv: String,
    now: &'h (dyn Fn() -> Timestamp + Sync),
    pause: &'h (dyn Fn(Duration) -> bool + Sync),
    /// The format of results. Errors always have `format`.
    result_format: Format,
    stdin_is_terminal: bool,
    pretty: bool,
    io: Mutex<Io<'h>>,
    config: OnceLock<Result<Option<Config>>>,
    system_roots: OnceLock<TrustRoots>,
    secrets: Mutex<HashMap<(String, String), Option<Secret>>>,
    all_secrets_are_read: OnceLock<()>,
}

struct Io<'h> {
    stdin: &'h mut (dyn Read + Send),
    stdout: &'h mut (dyn Write + Send),
    stderr: &'h mut (dyn Write + Send),
    read_hidden: &'h mut (dyn FnMut(&str) -> io::Result<String> + Send),
}

impl<'h> Runtime<'h> {
    /// `format` is `None` for `auto`.
    pub fn new(host: &'h mut Host<'_>, format: Option<Format>) -> Self {
        let redactor = Redactor::new();
        redactor.keep_words(
            App::ALL
                .iter()
                .map(|app| app.as_str())
                .collect::<Vec<_>>()
                .as_slice(),
        );
        redactor.keep_words(
            ErrorKind::ALL
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .as_slice(),
        );
        let auto = if host.stdout_is_terminal {
            Format::Text
        } else {
            Format::Json
        };
        let format = format.unwrap_or(auto);
        Self {
            env: host.env.clone(),
            redactor,
            format,
            result_format: format,
            interactive: host.stdin_is_terminal && host.stderr_is_terminal,
            time_zone: host.time_zone.clone(),
            local_hosts: host.local_hosts.clone(),
            plex_tv: host.plex_tv.clone(),
            now: host.now,
            pause: host.pause,
            stdin_is_terminal: host.stdin_is_terminal,
            pretty: host.stdout_is_terminal,
            io: Mutex::new(Io {
                stdin: &mut *host.stdin,
                stdout: &mut *host.stdout,
                stderr: &mut *host.stderr,
                read_hidden: &mut *host.read_hidden,
            }),
            config: OnceLock::new(),
            system_roots: OnceLock::new(),
            secrets: Mutex::default(),
            all_secrets_are_read: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn now(&self) -> Timestamp {
        (self.now)()
    }

    /// Waits between two results of a series. False when the command should finish now.
    #[must_use]
    pub fn pause(&self, duration: Duration) -> bool {
        (self.pause)(duration)
    }

    pub fn config_file(&self) -> Result<PathBuf> {
        self.env.config_file()
    }

    /// The config, or `not_configured` when there is none.
    pub fn config(&self) -> Result<&Config> {
        self.optional_config()?.ok_or_else(|| {
            Error::not_configured("There is no config yet").with_hint("Run: mediactl init")
        })
    }

    pub fn optional_config(&self) -> Result<Option<&Config>> {
        let loaded = self.config.get_or_init(|| {
            let path = self.config_file()?;
            self.redactor.keep_path(&path);
            self.redactor.keep_path(&secret::store_path(&path));
            let config = config::load(&path)?;
            if let Some(config) = &config {
                self.keep_names(config);
            }
            Ok(config)
        });
        loaded.as_ref().map(Option::as_ref).map_err(Clone::clone)
    }

    /// Keeps the service names readable, even when a password is equal to one, and the files that hold a secret.
    pub fn keep_names(&self, config: &Config) {
        let names: Vec<&str> = config
            .all_services()
            .iter()
            .map(|item| item.name.as_str())
            .collect();
        self.redactor.keep_words(names.as_slice());
        let directory = self.config_file().unwrap_or_default();
        for service in config.all_services() {
            for reference in service.secrets.values().chain(service.headers.values()) {
                if let SecretSource::File(path) = &reference.source {
                    self.redactor
                        .keep_path(&files::directory_of(&directory).join(path));
                }
            }
        }
    }

    /// The environment of a program that mediactl starts, without the variables of `{ env = "..." }`. They hold the
    /// secrets of the services, and the program could print them or pass them on. The command of a secret keeps them: it
    /// can need one to log in to a password manager, and its output is never shown.
    #[must_use]
    pub fn child_env(&self) -> Env {
        // Without a config that can be read, nobody knows such a name.
        let config = self.optional_config().ok().flatten();
        let services = config.into_iter().flat_map(Config::all_services);
        let references = services.flat_map(|service| {
            // A user name is no secret, and its variable can be `USER`.
            let secrets = service.secrets.iter();
            let secrets = secrets.filter(|(field, _)| field.is_hidden());
            secrets
                .map(|(_, reference)| reference)
                .chain(service.headers.values())
        });
        let names: Vec<&str> = references
            .filter_map(|reference| match &reference.source {
                SecretSource::Env(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        self.env.without(&names)
    }

    /// The value of a secret field, from the config, the environment or the secret store.
    pub fn secret(&self, service: &Service, field: Field) -> Result<Option<Secret>> {
        self.resolve(
            service,
            field.as_str(),
            service.secrets.get(&field),
            field.is_hidden(),
        )
    }

    /// Like `secret`, and tells the user how to set one that is missing.
    pub fn required_secret(&self, service: &Service, field: Field) -> Result<Secret> {
        self.secret(service, field)?.ok_or_else(|| {
            let name = &service.name;
            let place = service
                .app
                .secret_field(field)
                .map_or("", |item| item.place);
            Error::not_configured(format!("{name} has no {field}")).with_hint(format!(
                "Run: mediactl secret set {name}.{field}, or set {}. Find it here: {place}",
                secret::env_name(name, field.as_str())
            ))
        })
    }

    /// Reads the secrets of every service, so that the redactor knows them. For output that anything can be in, such as
    /// a log or what a program prints: it can hold the secret of a service that this command does not use.
    ///
    /// A secret that can't be read is a note and no error, because the output does not need it.
    pub fn hide_all_secrets(&self) -> Result<()> {
        let services = match self.optional_config()? {
            Some(config) => config.all_services(),
            None => &[],
        };
        // Sections that run side by side wait here for the first one, and nobody shows output before it is done.
        self.all_secrets_are_read.get_or_init(|| {
            let problems = in_parallel(services, |service| self.read_secrets(service));
            for error in problems.iter().flatten() {
                self.note(&format!(
                    "! {}. If this secret is in the output, it is not hidden",
                    error.message
                ));
            }
        });
        Ok(())
    }

    /// Returns why some of them could not be read.
    fn read_secrets(&self, service: &Service) -> Vec<Error> {
        let fields = service.app.secret_fields().iter().map(|item| item.field);
        let fields = fields
            .filter(|field| field.is_hidden())
            .filter_map(|field| self.secret(service, field).err());
        let headers = service
            .headers
            .iter()
            .filter_map(|(name, reference)| self.header(service, name, reference).err());
        let problems = fields.chain(headers).collect();
        // Transmission gets both in one header. A user name that can't be read is no secret, and no reason for a note.
        if let Ok(Some(password)) = self.secret(service, Field::Password) {
            let user = self.secret(service, Field::Username).ok().flatten();
            let _ = secret::basic_login(user.as_ref(), Some(&password), &self.redactor);
        }
        problems
    }

    /// A header of the config. What stands in it behind `Basic` or `Bearer` is hidden too.
    fn header(
        &self,
        service: &Service,
        name: &str,
        reference: &SecretRef,
    ) -> Result<Option<Secret>> {
        let value = self.resolve(service, &format!("headers.{name}"), Some(reference), true)?;
        if let Some(value) = &value {
            secret::hide_header(value.expose(), &self.redactor);
        }
        Ok(value)
    }

    fn resolve(
        &self,
        service: &Service,
        field: &str,
        reference: Option<&SecretRef>,
        hidden: bool,
    ) -> Result<Option<Secret>> {
        let key = (service.name.clone(), field.to_owned());
        if let Some(known) = lock(&self.secrets).get(&key) {
            return Ok(known.clone());
        }
        // The cache is not locked here: a secret command can take half a minute, and other services go on.
        let config_file = self.config_file()?;
        let label = format!("{}.{field}", service.name);
        let value = match reference {
            Some(reference) => {
                Some(reference.read(&label, &self.env, files::directory_of(&config_file))?)
            }
            None => match self.env.get(&secret::env_name(&service.name, field)) {
                Some(value) => Some(value.to_owned()),
                None => secret::read_store(&config_file)?.remove(&label),
            },
        };
        let secret = value.map(|value| {
            if hidden {
                Secret::new(&value, &self.redactor)
            } else {
                Secret::visible(&value)
            }
        });
        lock(&self.secrets).insert(key, secret.clone());
        Ok(secret)
    }

    /// A client for the address of a service, with the headers of the config. The adapter adds the credential.
    pub fn http(&self, service: &Service) -> Result<HttpClient> {
        let needs_tls = [Some(service.url.as_str()), service.proxy.as_deref()]
            .iter()
            .flatten()
            .any(|url| url.starts_with("https:"));
        let mut client = HttpClient::new(HttpSettings {
            name: &service.name,
            url: &service.url,
            proxy: service.proxy.as_deref(),
            timeout: service.timeout,
            roots: needs_tls.then(|| self.trust_roots(service)).transpose()?,
            retry_reads: true,
            redactor: self.redactor.clone(),
        })?;
        for (name, reference) in &service.headers {
            if let Some(value) = self.header(service, name, reference)? {
                client = client.with_secret_header(name, &value)?;
            }
        }
        Ok(client)
    }

    /// A client for another origin than the one of the service, for the one exception in the design: plex.tv. It sends
    /// nothing of the service: the `headers` and the `proxy` of the config are for the address of the service only.
    pub fn http_to(&self, service: &Service, origin: &str) -> Result<HttpClient> {
        let url = Url::parse(origin)
            .ok()
            .filter(|url| url.scheme() == "https");
        let Some(host) = url.as_ref().and_then(Url::host_str) else {
            return Err(Error::internal("Another origin must be an https address"));
        };
        HttpClient::new(HttpSettings {
            name: host,
            url: origin,
            proxy: None,
            timeout: service.timeout,
            roots: Some(self.trust_roots(service)?),
            retry_reads: true,
            redactor: self.redactor.clone(),
        })
    }

    fn trust_roots(&self, service: &Service) -> Result<TrustRoots> {
        let system = self.system_roots();
        match &service.ca_file {
            Some(path) => system.with_file(path),
            None => Ok(system.clone()),
        }
    }

    pub fn system_roots(&self) -> &TrustRoots {
        self.system_roots.get_or_init(TrustRoots::system)
    }

    /// A note for a person, on stderr. Never a result.
    pub fn note(&self, text: &str) {
        let text = super::output::shown_text(text, &self.redactor);
        // A note is not worth a failure when stderr is closed.
        let _ = writeln!(lock(&self.io).stderr, "{text}");
    }

    /// Asks a question and reads one line. The answer has no spaces around it.
    pub fn prompt(&self, question: &str) -> Result<String> {
        self.require_person()?;
        let question = super::output::shown_text(question, &self.redactor);
        let mut io = lock(&self.io);
        write!(io.stderr, "{question} ")
            .and_then(|()| io.stderr.flush())
            .map_err(|_| cancelled())?;
        let Some(line) = read_line(io.stdin).ok().flatten() else {
            // The question has no line end, and an error must be a line of its own.
            let _ = writeln!(io.stderr);
            return Err(cancelled());
        };
        Ok(line.trim().to_owned())
    }

    /// Asks for a secret without echo. An empty answer is `None`.
    pub fn prompt_secret(&self, question: &str) -> Result<Option<Secret>> {
        self.require_person()?;
        let question = super::output::shown_text(question, &self.redactor);
        let answer = (lock(&self.io).read_hidden)(&question).map_err(|_| {
            Error::new(
                ErrorKind::InputRequired,
                "The terminal can't hide what you type",
            )
            .with_hint("Give the value on stdin instead.")
        })?;
        Ok((!answer.is_empty()).then(|| Secret::new(&answer, &self.redactor)))
    }

    fn require_person(&self) -> Result<()> {
        if self.interactive {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::InputRequired,
            "This needs an answer, and there is no terminal to ask",
        ))
    }

    /// Everything on stdin. A terminal is refused: the text would be visible, and nothing says that it is expected.
    pub fn read_stdin(&self) -> Result<String> {
        if self.stdin_is_terminal {
            return Err(Error::new(
                ErrorKind::InputRequired,
                "This needs input on stdin",
            ));
        }
        let mut io = lock(&self.io);
        let bytes = read_limited(&mut *io.stdin, MAX_STDIN_BYTES)
            .map_err(|error| Error::usage(format!("Cannot read stdin: {}", error.kind())))?
            .ok_or_else(|| Error::usage("The input on stdin is too large"))?;
        String::from_utf8(bytes).map_err(|_| Error::usage("The input on stdin is not text"))
    }

    /// For a command whose result is a text for another program. Errors keep their format.
    pub fn print_results_as_text(&mut self) {
        self.result_format = Format::Text;
    }

    /// Prints a result. A command that gives a series of results calls it itself.
    pub fn emit(&self, outcome: &Outcome) -> Result<()> {
        self.print(&outcome.render(self.result_format, self.pretty, &self.redactor))
    }

    /// Prints text of mediactl's own, such as the help.
    pub fn print(&self, text: &str) -> Result<()> {
        let mut io = lock(&self.io);
        match io
            .stdout
            .write_all(text.as_bytes())
            .and_then(|()| io.stdout.flush())
        {
            // The reader has what it wants, for example `mediactl status | head -1`.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(Error::internal(format!(
                "Cannot write the result: {}",
                error.kind()
            ))),
            Ok(()) => Ok(()),
        }
    }

    /// The last line of stderr.
    pub fn print_error(&self, error: &Error) {
        let text = super::output::render_error(error, self.format, &self.redactor);
        // The exit code still tells what happened when stderr is closed.
        let _ = lock(&self.io).stderr.write_all(text.as_bytes());
    }
}

fn cancelled() -> Error {
    Error::new(ErrorKind::InputRequired, "Cancelled. Nothing was changed")
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One byte at a time, so nothing after the line is taken from the next reader.
fn read_line(input: &mut dyn Read) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut byte = [0];
    while line.len() < 4096 {
        match input.read(&mut byte) {
            Ok(0) if line.is_empty() => return Ok(None),
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => line.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// Runs `work` for all items at the same time. The results have the order of the items.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    thread::scope(|scope| {
        let threads: Vec<_> = items
            .iter()
            .map(|item| scope.spawn(|| work(item)))
            .collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// Nobody ends before all have started, so work that runs one after the other would wait for the whole limit.
    #[test]
    fn parallel_work_runs_at_the_same_time_and_keeps_the_order() {
        let begun = AtomicUsize::new(0);
        let limit = Instant::now() + Duration::from_secs(20);
        let results = in_parallel(&[3_u64, 1, 2], |item| {
            begun.fetch_add(1, Ordering::SeqCst);
            while begun.load(Ordering::SeqCst) < 3 && Instant::now() < limit {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(item * 10));
            (*item, begun.load(Ordering::SeqCst))
        });
        assert_eq!(results, [(3, 3), (1, 3), (2, 3)]);
    }

    #[test]
    fn a_line_is_read_without_the_rest() {
        let mut input: &[u8] = b"one\ntwo";
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("one"));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("two"));
        assert_eq!(read_line(&mut input).unwrap(), None);
    }
}
