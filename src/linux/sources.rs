//! Mapping SANE's free-form "source" names ("Flatbed", "ADF", "ADF Duplex",
//! "Automatic Document Feeder", "Transparency Unit", ...) to pagescan's
//! flatbed and feeder sources. No SANE calls here.
use crate::{Source, SourceChoice, SourceKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Flatbed,
    Feeder {
        duplex: bool,
    },
    /// Film, slides, a feeder's back side on its own ("ADF Back", "ADF Rear"),
    /// and anything else that is not a whole page source. Not listed.
    Other,
}

fn kind(name: &str) -> Kind {
    let lower = name.to_lowercase();
    // fujitsu, canon_dr, epjitsu and kvs list "ADF Front", "ADF Back" and
    // "ADF Duplex": the back side alone is no use for either choice, and
    // picking it for two-sided scanning would scan only the backs.
    if ["back", "rear"].iter().any(|w| lower.contains(w)) && !lower.contains("duplex") {
        return Kind::Other;
    }
    let duplex = ["duplex", "both"].iter().any(|w| lower.contains(w));
    if ["flatbed", "platen", "glass"]
        .iter()
        .any(|w| lower.contains(w))
    {
        Kind::Flatbed
    } else if duplex
        || ["adf", "feeder", "document", "automatic"]
            .iter()
            .any(|w| lower.contains(w))
    {
        Kind::Feeder { duplex }
    } else if lower == "normal" {
        // Some backends call the flatbed "Normal" next to "TMA"/"Film".
        Kind::Flatbed
    } else {
        Kind::Other
    }
}

/// The sources to list. A device with no "source" option has one flatbed.
pub fn sources(names: &[String]) -> Vec<Source> {
    if names.is_empty() {
        return vec![Source {
            id: "flatbed".into(),
            kind: SourceKind::Flatbed,
            duplex: false,
        }];
    }
    let has_duplex = names
        .iter()
        .any(|n| kind(n) == Kind::Feeder { duplex: true });
    let has_simplex = names
        .iter()
        .any(|n| kind(n) == Kind::Feeder { duplex: false });
    names
        .iter()
        .filter_map(|name| match kind(name) {
            Kind::Flatbed => Some(Source {
                id: name.clone(),
                kind: SourceKind::Flatbed,
                duplex: false,
            }),
            Kind::Feeder { duplex: false } => Some(Source {
                id: name.clone(),
                kind: SourceKind::Feeder,
                duplex: has_duplex,
            }),
            // A duplex-only feeder is listed; next to a one-sided one, it is
            // what `--duplex` picks instead of a source of its own.
            Kind::Feeder { duplex: true } if !has_simplex => Some(Source {
                id: name.clone(),
                kind: SourceKind::Feeder,
                duplex: true,
            }),
            _ => None,
        })
        .collect()
}

/// The SANE source value to set (`None` leaves the device's default), and
/// what kind of source it is.
#[derive(Debug, PartialEq, Eq)]
pub struct Chosen {
    pub name: Option<String>,
    pub kind: SourceKind,
}

pub fn choose(names: &[String], choice: &SourceChoice, duplex: bool) -> Result<Chosen, String> {
    let listed = sources(names);
    let by_kind = |wanted: SourceKind| listed.iter().find(|s| s.kind == wanted);
    let source = match choice {
        SourceChoice::Auto => by_kind(SourceKind::Flatbed).or(listed.first()),
        SourceChoice::Flatbed => by_kind(SourceKind::Flatbed),
        SourceChoice::Feeder => by_kind(SourceKind::Feeder),
        SourceChoice::Id(id) => {
            listed
                .iter()
                .find(|s| s.id == *id)
                .or_else(|| match id.to_lowercase().as_str() {
                    "flatbed" => by_kind(SourceKind::Flatbed),
                    "feeder" => by_kind(SourceKind::Feeder),
                    _ => None,
                })
        }
    };
    let Some(source) = source else {
        return Err("The scanner does not have the requested source.".into());
    };
    if duplex && !(source.kind == SourceKind::Feeder && source.duplex) {
        return Err("This source cannot scan both sides.".into());
    }
    // A device without a "source" option uses its only source as it is.
    let mut name = (!names.is_empty()).then(|| source.id.clone());
    if duplex
        && kind(&source.id) != (Kind::Feeder { duplex: true })
        && let Some(both) = names
            .iter()
            .find(|n| kind(n) == Kind::Feeder { duplex: true })
    {
        name = Some(both.clone());
    }
    Ok(Chosen {
        name,
        kind: source.kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn common_backend_names_map_to_flatbed_and_feeder() {
        let listed = sources(&names(&[
            "Flatbed",
            "ADF",
            "ADF Duplex",
            "Transparency Unit",
        ]));
        let summary: Vec<_> = listed
            .iter()
            .map(|s| (s.id.as_str(), s.kind, s.duplex))
            .collect();
        assert_eq!(
            summary,
            [
                ("Flatbed", SourceKind::Flatbed, false),
                ("ADF", SourceKind::Feeder, true)
            ]
        );
        let listed = sources(&names(&["Flatbed", "Automatic Document Feeder"]));
        assert_eq!(listed[1].kind, SourceKind::Feeder);
        assert!(!listed[1].duplex);
    }

    #[test]
    fn a_device_without_a_source_option_is_a_flatbed() {
        let listed = sources(&[]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, SourceKind::Flatbed);
        let chosen = choose(&[], &SourceChoice::Auto, false).unwrap();
        assert_eq!(chosen.name, None);
    }

    #[test]
    fn duplex_switches_to_the_two_sided_feeder_value() {
        let list = names(&["Flatbed", "ADF Front", "ADF Duplex"]);
        let chosen = choose(&list, &SourceChoice::Feeder, true).unwrap();
        assert_eq!(chosen.name.as_deref(), Some("ADF Duplex"));
        assert_eq!(chosen.kind, SourceKind::Feeder);
        assert_eq!(
            choose(&list, &SourceChoice::Feeder, false)
                .unwrap()
                .name
                .as_deref(),
            Some("ADF Front")
        );
        assert!(choose(&list, &SourceChoice::Flatbed, true).is_err());
    }

    #[test]
    fn fujitsu_style_sources_pick_adf_duplex_never_adf_back() {
        // The order fujitsu, canon_dr, epjitsu and kvs list them in.
        let list = names(&["Flatbed", "ADF Front", "ADF Back", "ADF Duplex"]);
        let listed = sources(&list);
        let summary: Vec<_> = listed
            .iter()
            .map(|s| (s.id.as_str(), s.kind, s.duplex))
            .collect();
        assert_eq!(
            summary,
            [
                ("Flatbed", SourceKind::Flatbed, false),
                ("ADF Front", SourceKind::Feeder, true)
            ]
        );
        let pick = |duplex| {
            choose(&list, &SourceChoice::Feeder, duplex)
                .unwrap()
                .name
                .unwrap()
        };
        assert_eq!(pick(true), "ADF Duplex");
        assert_eq!(pick(false), "ADF Front");
        // Without a duplex source the back alone is not offered at all.
        let list = names(&["ADF Front", "ADF Back"]);
        assert_eq!(sources(&list).len(), 1);
        assert!(choose(&list, &SourceChoice::Feeder, true).is_err());
        assert_eq!(
            sources(&names(&["ADF Rear"])).len(),
            0,
            "a rear-only source is not a page source"
        );
    }

    #[test]
    fn a_duplex_only_feeder_is_listed_and_chosen() {
        let list = names(&["Flatbed", "Duplex"]);
        let listed = sources(&list);
        assert_eq!(listed[1].id, "Duplex");
        assert!(listed[1].duplex);
        assert_eq!(
            choose(&list, &SourceChoice::Feeder, true)
                .unwrap()
                .name
                .as_deref(),
            Some("Duplex")
        );
    }

    #[test]
    fn auto_prefers_the_flatbed_and_ids_are_matched_exactly_or_by_kind() {
        let list = names(&["ADF", "Flatbed"]);
        assert_eq!(
            choose(&list, &SourceChoice::Auto, false)
                .unwrap()
                .name
                .as_deref(),
            Some("Flatbed")
        );
        assert_eq!(
            choose(&list, &SourceChoice::Id("ADF".into()), false)
                .unwrap()
                .name
                .as_deref(),
            Some("ADF")
        );
        assert_eq!(
            choose(&list, &SourceChoice::Id("feeder".into()), false)
                .unwrap()
                .name
                .as_deref(),
            Some("ADF")
        );
        assert!(choose(&list, &SourceChoice::Id("Film".into()), false).is_err());
        assert!(choose(&names(&["Flatbed"]), &SourceChoice::Feeder, false).is_err());
    }
}
