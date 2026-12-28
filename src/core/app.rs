//! The apps that mediactl knows, and the secrets that each one takes.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum App {
    Radarr,
    Sonarr,
    Transmission,
    Jackett,
    Flaresolverr,
    Plex,
    Tdarr,
}

/// A key of `[services.<name>]` that holds a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    ApiKey,
    Token,
    Username,
    Password,
    AdminPassword,
}

#[derive(Debug, Clone, Copy)]
pub struct SecretField {
    pub field: Field,
    pub required: bool,
    /// Tells a person where to find the value.
    pub place: &'static str,
}

impl App {
    pub const ALL: [Self; 7] = [
        Self::Radarr,
        Self::Sonarr,
        Self::Transmission,
        Self::Jackett,
        Self::Flaresolverr,
        Self::Plex,
        Self::Tdarr,
    ];

    /// The value of `type` in the config and in results.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Radarr => "radarr",
            Self::Sonarr => "sonarr",
            Self::Transmission => "transmission",
            Self::Jackett => "jackett",
            Self::Flaresolverr => "flaresolverr",
            Self::Plex => "plex",
            Self::Tdarr => "tdarr",
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Radarr => "Radarr",
            Self::Sonarr => "Sonarr",
            Self::Transmission => "Transmission",
            Self::Jackett => "Jackett",
            Self::Flaresolverr => "FlareSolverr",
            Self::Plex => "Plex",
            Self::Tdarr => "Tdarr",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|app| app.as_str() == text)
    }

    /// `radarr` and `radarr-4k` are both Radarr.
    #[must_use]
    pub fn from_service_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|app| name.starts_with(app.as_str()))
    }

    #[must_use]
    pub const fn secret_fields(self) -> &'static [SecretField] {
        match self {
            Self::Radarr => &[SecretField {
                field: Field::ApiKey,
                required: true,
                place: "Radarr > Settings > General > API Key",
            }],
            Self::Sonarr => &[SecretField {
                field: Field::ApiKey,
                required: true,
                place: "Sonarr > Settings > General > API Key",
            }],
            Self::Transmission => &[
                SecretField {
                    field: Field::Username,
                    required: false,
                    place: "The user name of the Transmission web page, if it asks for one",
                },
                SecretField {
                    field: Field::Password,
                    required: false,
                    place: "The password of the Transmission web page, if it asks for one",
                },
            ],
            Self::Jackett => &[
                SecretField {
                    field: Field::ApiKey,
                    required: true,
                    place: "Jackett dashboard, top right: API Key",
                },
                SecretField {
                    field: Field::AdminPassword,
                    required: false,
                    place: "The admin password of the Jackett dashboard. Only for its log and settings",
                },
            ],
            Self::Flaresolverr => &[],
            Self::Plex => &[SecretField {
                field: Field::Token,
                required: true,
                place: "Plex support article \"Finding an authentication token / X-Plex-Token\"",
            }],
            Self::Tdarr => &[SecretField {
                field: Field::ApiKey,
                required: false,
                place: "Tdarr > Tools > API keys. Only needed when the Tdarr login is on",
            }],
        }
    }

    #[must_use]
    pub fn secret_field(self, field: Field) -> Option<&'static SecretField> {
        self.secret_fields().iter().find(|item| item.field == field)
    }
}

impl fmt::Display for App {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Field {
    pub const ALL: [Self; 5] = [
        Self::ApiKey,
        Self::Token,
        Self::Username,
        Self::Password,
        Self::AdminPassword,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::Token => "token",
            Self::Username => "username",
            Self::Password => "password",
            Self::AdminPassword => "admin_password",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|field| field.as_str() == text)
    }

    /// A user name may be shown. Everything else is hidden from all output.
    #[must_use]
    pub const fn is_hidden(self) -> bool {
        !matches!(self, Self::Username)
    }
}

impl fmt::Display for Field {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_name_gives_the_app() {
        assert_eq!(App::from_service_name("radarr-4k"), Some(App::Radarr));
        assert_eq!(App::from_service_name("films"), None);
        for app in App::ALL {
            assert_eq!(App::parse(app.as_str()), Some(app));
            assert_eq!(App::from_service_name(app.as_str()), Some(app));
        }
    }
}
