//! The compiler's lookups on a local lake: superdb-compiler's
//! [`Catalog`] on [`Root`].

use superdb::{Context, Type};
use superdb_compiler::compiler::{Catalog, TableInfo};
use superdb_dag::Uuid;

use crate::root::Root;

impl Catalog for Root {
    fn table_id(&self, name: &str) -> Result<Uuid, String> {
        Root::table_id(self, name).map_err(|e| e.to_string())
    }

    fn table(&self, id: Uuid) -> Result<TableInfo, String> {
        let table = self.open_table(id).map_err(|e| e.to_string())?;
        Ok(TableInfo {
            id,
            name: table.name().to_string(),
            sort_keys: table.config.sort_keys.clone(),
        })
    }

    fn commit_object(&self, table: Uuid, branch: &str) -> Result<Uuid, String> {
        Root::commit_object(self, table, branch).map_err(|e| e.to_string())
    }

    fn table_type(
        &self,
        sctx: &Context,
        table: Uuid,
        commit: Uuid,
    ) -> Result<Option<Type>, String> {
        Root::table_type(self, sctx, table, commit).map_err(|e| e.to_string())
    }

    fn list_tables(&self) -> Result<Vec<String>, String> {
        let tables = Root::list_tables(self).map_err(|e| e.to_string())?;
        Ok(tables.into_iter().map(|c| c.name).collect())
    }
}
