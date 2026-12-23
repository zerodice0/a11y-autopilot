//! Client for the portal permission store (`org.freedesktop.impl.portal.PermissionStore`).
//!
//! xdg-desktop-portal remembers which applications may take screenshots in this
//! store: the table `screenshot` has one entry, also called `screenshot`, that
//! lists permission strings per application id. `yes` lets the request through
//! without asking, `no` refuses it and `ask` asks every time. An application
//! without a value is asked by the desktop.

use zbus::Connection;

const STORE_BUS: &str = "org.freedesktop.impl.portal.PermissionStore";
const STORE_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const STORE_IFACE: &str = "org.freedesktop.impl.portal.PermissionStore";
const TABLE: &str = "screenshot";
const ENTRY: &str = "screenshot";
const INPUT_TABLE: &str = "kde-authorized";
const INPUT_ENTRY: &str = "remote-desktop";
/// The store answers this while its table does not exist, which is the case
/// until the first permission has been written to it.
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";

/// What the store says about screenshots for one application id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// `yes`: requests are answered without a prompt.
    Allowed,
    /// `no`: requests are refused.
    Denied,
    /// `ask`: the desktop asks every time.
    Ask,
    /// Nothing is recorded; the desktop asks the user.
    Unset,
    /// A value this program does not know.
    Other(String),
}

impl Access {
    /// The permission string behind this value; `None` when nothing is stored.
    pub fn stored_value(&self) -> Option<&str> {
        match self {
            Access::Allowed => Some("yes"),
            Access::Denied => Some("no"),
            Access::Ask => Some("ask"),
            Access::Unset => None,
            Access::Other(value) => Some(value),
        }
    }

    /// Reads the permission strings the store keeps for an application. Only the
    /// first one is considered: this program never writes more than one.
    fn from_permissions(permissions: &[String]) -> Access {
        match permissions.first().map(String::as_str) {
            None => Access::Unset,
            Some("yes") => Access::Allowed,
            Some("no") => Access::Denied,
            Some("ask") => Access::Ask,
            Some(other) => Access::Other(other.to_string()),
        }
    }
}

async fn call<B>(conn: &Connection, method: &str, body: &B) -> zbus::Result<zbus::Message>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(Some(STORE_BUS), STORE_PATH, Some(STORE_IFACE), method, body)
        .await
}

fn is_not_found(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == NOT_FOUND)
}

/// The screenshot access recorded for `app_id`.
pub async fn access(conn: &Connection, app_id: &str) -> zbus::Result<Access> {
    recorded(conn, TABLE, ENTRY, app_id).await
}

/// The KDE RemoteDesktop backend checks whether its entry contains `yes`.
pub async fn input_access(conn: &Connection, app_id: &str) -> zbus::Result<Access> {
    recorded(conn, INPUT_TABLE, INPUT_ENTRY, app_id).await
}

async fn recorded(
    conn: &Connection,
    table: &str,
    entry: &str,
    app_id: &str,
) -> zbus::Result<Access> {
    match call(conn, "GetPermission", &(table, entry, app_id)).await {
        Ok(reply) => {
            let permissions: Vec<String> = reply.body().deserialize()?;
            Ok(Access::from_permissions(&permissions))
        }
        Err(e) if is_not_found(&e) => Ok(Access::Unset),
        Err(e) => Err(e),
    }
}

/// Records that `app_id` may take screenshots without being asked. Writing the
/// same value again changes nothing.
pub async fn allow(conn: &Connection, app_id: &str) -> zbus::Result<()> {
    grant(conn, TABLE, ENTRY, app_id).await
}

/// Explicitly pre-authorizes keyboard and pointer control through KDE's portal.
pub async fn allow_input(conn: &Connection, app_id: &str) -> zbus::Result<()> {
    grant(conn, INPUT_TABLE, INPUT_ENTRY, app_id).await
}

async fn grant(conn: &Connection, table: &str, entry: &str, app_id: &str) -> zbus::Result<()> {
    call(
        conn,
        "SetPermission",
        &(table, true, entry, app_id, &["yes"][..]),
    )
    .await?;
    Ok(())
}

/// Removes whatever is recorded for `app_id`; the desktop asks again afterwards.
/// Removing nothing is not an error.
pub async fn forget(conn: &Connection, app_id: &str) -> zbus::Result<()> {
    revoke(conn, TABLE, ENTRY, app_id).await
}

/// Revokes just this application's KDE pre-authorization.
pub async fn forget_input(conn: &Connection, app_id: &str) -> zbus::Result<()> {
    revoke(conn, INPUT_TABLE, INPUT_ENTRY, app_id).await
}

async fn revoke(conn: &Connection, table: &str, entry: &str, app_id: &str) -> zbus::Result<()> {
    match call(conn, "DeletePermission", &(table, entry, app_id)).await {
        Ok(_) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::super::test_peer::{run, serving};
    use super::*;

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.freedesktop.portal.Error")]
    enum StoreError {
        #[zbus(error)]
        ZBus(zbus::Error),
        NotFound(String),
    }

    /// One `SetPermission` call as the store received it.
    type Write = (String, bool, String, String, Vec<String>);

    /// Application id to permissions.
    type Table = HashMap<String, Vec<String>>;

    /// The permission store as it behaves on a real system: the table does not
    /// exist before the first permission is written, and until then reads and
    /// deletes fail with `NotFound`. Deleting a permission that is not there
    /// succeeds once the table exists.
    #[derive(Default)]
    struct Store {
        /// `None` until the table exists.
        table: Arc<Mutex<Option<Table>>>,
        writes: Arc<Mutex<Vec<Write>>>,
    }

    #[zbus::interface(name = "org.freedesktop.impl.portal.PermissionStore")]
    impl Store {
        fn get_permission(
            &self,
            _table: String,
            _id: String,
            app: String,
        ) -> Result<Vec<String>, StoreError> {
            match &*self.table.lock().unwrap() {
                None => Err(StoreError::NotFound("No entry for screenshot".into())),
                Some(apps) => Ok(apps.get(&app).cloned().unwrap_or_default()),
            }
        }

        fn set_permission(
            &self,
            table: String,
            create: bool,
            id: String,
            app: String,
            permissions: Vec<String>,
        ) -> Result<(), StoreError> {
            let mut stored = self.table.lock().unwrap();
            if stored.is_none() && !create {
                return Err(StoreError::NotFound("No entry for screenshot".into()));
            }
            stored
                .get_or_insert_with(HashMap::new)
                .insert(app.clone(), permissions.clone());
            self.writes
                .lock()
                .unwrap()
                .push((table, create, id, app, permissions));
            Ok(())
        }

        fn delete_permission(
            &self,
            _table: String,
            _id: String,
            app: String,
        ) -> Result<(), StoreError> {
            match &mut *self.table.lock().unwrap() {
                None => Err(StoreError::NotFound("No entry for screenshot".into())),
                Some(apps) => {
                    apps.remove(&app);
                    Ok(())
                }
            }
        }
    }

    #[test]
    fn allowing_twice_stores_the_same_single_permission() {
        run(async {
            let store = Store::default();
            let writes = Arc::clone(&store.writes);
            let (_server, client) = serving(|b| b.serve_at(STORE_PATH, store)).await;
            let app = "io.github.example.App";

            // Nothing is stored yet, and the missing table is not an error.
            assert_eq!(access(&client, app).await.unwrap(), Access::Unset);
            allow(&client, app).await.unwrap();
            allow(&client, app).await.unwrap();
            assert_eq!(access(&client, app).await.unwrap(), Access::Allowed);

            // The first write has to create the table, and both write `yes` only.
            let expected: Write = (
                "screenshot".into(),
                true,
                "screenshot".into(),
                app.into(),
                vec!["yes".into()],
            );
            assert_eq!(*writes.lock().unwrap(), [expected.clone(), expected]);
        });
    }

    #[test]
    fn forgetting_what_is_not_stored_is_not_an_error() {
        run(async {
            let (_server, client) = serving(|b| b.serve_at(STORE_PATH, Store::default())).await;
            let app = "io.github.example.App";

            // No table at all, then a table without this application.
            forget(&client, app).await.unwrap();
            allow(&client, "io.github.example.Other").await.unwrap();
            forget(&client, app).await.unwrap();

            allow(&client, app).await.unwrap();
            forget(&client, app).await.unwrap();
            forget(&client, app).await.unwrap();
            assert_eq!(access(&client, app).await.unwrap(), Access::Unset);
            assert_eq!(
                access(&client, "io.github.example.Other").await.unwrap(),
                Access::Allowed,
                "other applications keep their permission"
            );
        });
    }

    #[test]
    fn only_the_first_permission_string_counts() {
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(Access::from_permissions(&[]), Access::Unset);
        assert_eq!(
            Access::from_permissions(&strings(&["yes"])),
            Access::Allowed
        );
        assert_eq!(
            Access::from_permissions(&strings(&["no", "yes"])),
            Access::Denied
        );
        assert_eq!(Access::from_permissions(&strings(&["ask"])), Access::Ask);
        assert_eq!(
            Access::from_permissions(&strings(&["later"])),
            Access::Other("later".to_string())
        );
    }
}
