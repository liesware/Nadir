pub(crate) const GENERATOR_MODES: &[&str] = &["alpha", "alphanum", "num", "raw", "hex", "base64url"];
const GENERATOR_ALIASES: &[&str] = &["alphanumeric"];
const CATALOG_MODES: &[&str] = &["edge_cases", "unconstrained"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModeOwner {
    Json,
    Http,
    Envar,
    Body,
}

impl ModeOwner {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Http => "http",
            Self::Envar => "envar",
            Self::Body => "body",
        }
    }

    pub(crate) fn modes(self) -> Vec<&'static str> {
        let mut modes = Vec::new();
        match self {
            Self::Json | Self::Http => {
                modes.extend(["edge_cases", "schema_valid", "unconstrained", "schema", "values"]);
                modes.extend(GENERATOR_MODES);
                modes.extend(GENERATOR_ALIASES);
                if self == Self::Http {
                    modes.extend(["absent", "methods"]);
                }
            }
            Self::Envar => {
                modes.extend(GENERATOR_MODES);
                modes.push("absent");
                modes.extend(CATALOG_MODES);
            }
            Self::Body => modes.extend(GENERATOR_MODES),
        }
        modes
    }

    pub(crate) fn accepts(self, mode: &str) -> bool {
        self.modes().contains(&mode)
    }
}

pub(crate) fn is_generator(mode: &str) -> bool {
    GENERATOR_MODES.contains(&mode) || GENERATOR_ALIASES.contains(&mode)
}

pub(crate) fn generator_list() -> String {
    match GENERATOR_MODES.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_owner_lists_the_generators_once() {
        for owner in [ModeOwner::Json, ModeOwner::Http, ModeOwner::Envar, ModeOwner::Body] {
            let modes = owner.modes();
            for generator in GENERATOR_MODES {
                assert_eq!(modes.iter().filter(|mode| *mode == generator).count(), 1, "{owner:?} {generator}");
            }
        }
        assert_eq!(generator_list(), "alpha, alphanum, num, raw, hex or base64url");
        assert!(ModeOwner::Http.accepts("absent") && !ModeOwner::Json.accepts("absent"));
        assert!(ModeOwner::Json.accepts("values") && !ModeOwner::Envar.accepts("values"));
    }
}
