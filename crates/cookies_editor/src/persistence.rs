use db::{ThreadSafeConnection, query, sql::domain::Domain, sql_macros::sql};
use workspace::{ItemId, WorkspaceId};

pub(crate) struct CookiesEditorDb(ThreadSafeConnection);

impl CookiesEditorDb {
    query! {
        pub(crate) async fn save_cookies_editor(
            item_id: ItemId,
            workspace_id: WorkspaceId,
        ) -> anyhow::Result<()> {
            INSERT OR REPLACE INTO cookies_editor(id, workspace_id)
            VALUES (?, ?)
        }
    }

    query! {
        pub(crate) fn get_cookies_editor(
            item_id: ItemId,
            workspace_id: WorkspaceId,
        ) -> anyhow::Result<Option<ItemId>> {
            SELECT id
            FROM cookies_editor
            WHERE id = ? AND workspace_id = ?
        }
    }
}

impl Domain for CookiesEditorDb {
    const NAME: &str = stringify!(CookiesEditorDb);
    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE IF NOT EXISTS cookies_editor(
            id INTEGER NOT NULL,
            workspace_id INTEGER NOT NULL,
            PRIMARY KEY(id, workspace_id),
            FOREIGN KEY(workspace_id) REFERENCES workspace(id)
            ON DELETE CASCADE
            ON UPDATE CASCADE
        ) STRICT;
    )];
}

db::static_connection!(CookiesEditorDb, [workspace::WorkspaceDb]);
