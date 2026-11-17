//! The tracker's user directory (design 3.5, ADR-0011): who a name is, for
//! the people the person names but no issue that syncs does. PeopleService
//! searches it on request (`w`, `tab`); the assistant asks it for the names
//! Claude reads out of an Item (M15 follow-up).

use todo_core::remote::RemoteUser;
use todo_core::{Person, PersonId};
use todo_store::Store;

/// What the directory says a name is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Who {
    /// Exactly one user: now a Person.
    One(Person),
    /// Several users the name could mean, best first.
    Several(Vec<RemoteUser>),
    /// No user; or no instance, or Jira could not be asked.
    Unknown,
}

/// The directory of the first configured instance, connected when first
/// asked, so a job whose names are all known never calls Jira.
pub(crate) struct Directory<'a> {
    store: &'a Store,
    instance: Option<todo_sync::Instance>,
    adapter: Option<Result<todo_jira::Adapter, ()>>,
}

impl<'a> Directory<'a> {
    pub(crate) fn new(store: &'a Store, instance: Option<todo_sync::Instance>) -> Self {
        Directory {
            store,
            instance,
            adapter: None,
        }
    }

    /// Who `name` is in the directory, by the rule `~name` follows among
    /// People (`todo_core::named`): exactly one user is added as a Person
    /// and returned; any failure (offline, a refused token) is `Unknown`,
    /// logged, never an error: a name left as text is what the person typed.
    pub(crate) async fn who(&mut self, name: &str) -> Who {
        let Some(instance) = self.instance.clone() else {
            return Who::Unknown;
        };
        if self.adapter.is_none() {
            self.adapter = Some(
                crate::sync::adapter_for(&instance)
                    .await
                    .map_err(|e| tracing::info!(error = %e, "the directory is unavailable")),
            );
        }
        let Some(Ok(adapter)) = &self.adapter else {
            return Who::Unknown;
        };
        // Data Center finds users whose username, name or address starts
        // with the query, so a whole name ("Jon Smith") finds no one: ask
        // for its first word, and let `named` choose among what comes back.
        let query = name.split_whitespace().next().unwrap_or(name);
        let found = match adapter.search_users(query).await {
            Ok(found) => found,
            Err(e) => {
                tracing::info!(error = %e, "searching the directory failed");
                return Who::Unknown;
            }
        };
        let named: Vec<RemoteUser> = todo_core::named(name, &found)
            .into_iter()
            .cloned()
            .collect();
        match named.as_slice() {
            [] => Who::Unknown,
            [one] => match self
                .store
                .add_remote_person(instance.id.clone(), one.clone())
                .await
            {
                Ok(person) => Who::One(person),
                Err(e) => {
                    tracing::warn!(error = %e, "adding a person from the directory failed");
                    Who::Unknown
                }
            },
            _ => Who::Several(named),
        }
    }
}

/// The known person `name` names exactly (`todo_core::match_person`).
pub(crate) fn known(name: &str, people: &[Person]) -> Option<PersonId> {
    match todo_core::match_person(name, people) {
        todo_core::Match::One(id) => Some(id),
        _ => None,
    }
}
