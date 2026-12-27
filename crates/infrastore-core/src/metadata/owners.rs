//! The optional registry of owners: the components and supplemental attributes
//! that time series and associations name by id.
//!
//! A store that does not require owners behaves as it always has: owner ids are
//! bare integers that nothing checks, and it has no registry. In a store that
//! requires them, the foreign keys in [`super::schema`] refuse rows that name
//! an owner it does not have.

use rusqlite::{Connection, OptionalExtension, ffi, params};

use super::{EndpointFilter, MetadataStore, PARENT_CHILD_TABLE, SUPPLEMENTAL_ATTRIBUTE_TABLE};
use crate::error::{Result, TimeSeriesError};
use crate::types::metadata::OwnerCategory;

/// A component or supplemental attribute, as much of it as the catalog needs to
/// check what refers to it. The rest stays with the consumer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Owner {
    /// Unique among all owners of a store, whichever their category.
    pub id: i64,
    pub category: OwnerCategory,
    pub owner_type: String,
    /// Unique among the owners of one type. `None` for types without names.
    pub name: Option<String>,
    /// `(field, id)` for each field that holds the id of another owner.
    pub references: Vec<(String, i64)>,
}

impl std::fmt::Display for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{} {name:?}", self.owner_type),
            None => write!(f, "{} {}", self.owner_type, self.id),
        }
    }
}

/// The extended code of a constraint violation, if `e` is one.
fn violation(e: &rusqlite::Error) -> Option<i32> {
    match e {
        rusqlite::Error::SqliteFailure(err, _)
            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Some(err.extended_code.get())
        }
        _ => None,
    }
}

fn map_owner_violation(e: rusqlite::Error, owner: &Owner) -> TimeSeriesError {
    match violation(&e) {
        Some(ffi::SQLITE_CONSTRAINT_PRIMARYKEY) => {
            TimeSeriesError::OwnerConflict(format!("{owner}: id {} is already in use", owner.id))
        }
        Some(ffi::SQLITE_CONSTRAINT_UNIQUE) => {
            TimeSeriesError::OwnerConflict(format!("{owner}: the name is already in use"))
        }
        _ => e.into(),
    }
}

fn category_from(code: i64) -> Result<OwnerCategory> {
    OwnerCategory::from_code(code)
        .ok_or_else(|| TimeSeriesError::IntegrityError(format!("unknown owner category {code}")))
}

impl MetadataStore {
    /// Insert owners, then their references, so that owners of one batch can
    /// refer to each other in any order.
    pub fn insert_owners(tx: &Connection, owners: &[Owner]) -> Result<()> {
        if !super::owners_required(tx)? {
            return Err(TimeSeriesError::InvalidParameter(
                "this store does not require owners, so it would not check them: \
                 call require_owners on the store before anything is added to it"
                    .into(),
            ));
        }
        let mut insert = tx.prepare_cached(
            "INSERT INTO owners (id, category, type, name) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for owner in owners {
            insert
                .execute(params![
                    owner.id,
                    owner.category.code(),
                    owner.owner_type,
                    owner.name
                ])
                .map_err(|e| map_owner_violation(e, owner))?;
        }
        owners
            .iter()
            .try_for_each(|o| Self::insert_references(tx, o))
    }

    fn insert_references(tx: &Connection, owner: &Owner) -> Result<()> {
        // `OR IGNORE` is for a field that lists one id twice. It does not apply
        // to foreign keys.
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO owner_references (owner_id, field, target_id)
             VALUES (?1, ?2, ?3)",
        )?;
        for (field, target) in &owner.references {
            insert
                .execute(params![owner.id, field, target])
                .map_err(|e| match violation(&e) {
                    Some(ffi::SQLITE_CONSTRAINT_FOREIGNKEY) => TimeSeriesError::UnregisteredOwner(
                        format!("{owner}: {field} is {target}, which is not registered"),
                    ),
                    _ => e.into(),
                })?;
        }
        Ok(())
    }

    /// Replace the name and references of a registered owner.
    pub fn update_owner(tx: &Connection, owner: &Owner) -> Result<()> {
        let updated = tx
            .prepare_cached(
                "UPDATE owners SET name = ?1 WHERE id = ?2 AND category = ?3 AND type = ?4",
            )?
            .execute(params![
                owner.name,
                owner.id,
                owner.category.code(),
                owner.owner_type
            ])
            .map_err(|e| map_owner_violation(e, owner))?;
        if updated == 0 {
            return Err(TimeSeriesError::UnregisteredOwner(format!(
                "there is no {} with id {}",
                owner.owner_type, owner.id
            )));
        }
        tx.prepare_cached("DELETE FROM owner_references WHERE owner_id = ?1")?
            .execute(params![owner.id])?;
        Self::insert_references(tx, owner)
    }

    /// Delete an owner with its time series and associations. Returns the
    /// `data_hash` of each removed series, for the caller to free.
    pub fn delete_owner(tx: &Connection, id: i64) -> Result<Vec<[u8; 32]>> {
        let category: i64 = tx
            .prepare_cached("SELECT category FROM owners WHERE id = ?1")?
            .query_row(params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                TimeSeriesError::UnregisteredOwner(format!("there is no owner with id {id}"))
            })?;
        // An owner that refers to itself does not hold itself in place.
        let holder = tx
            .prepare_cached(
                "SELECT o.type, o.id, r.field FROM owner_references r
                 JOIN owners o ON o.id = r.owner_id
                 WHERE r.target_id = ?1 AND r.owner_id <> ?1 LIMIT 1",
            )?
            .query_row(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        if let Some((by_type, by, field)) = holder {
            return Err(TimeSeriesError::OwnerConflict(format!(
                "{by_type} {by} refers to {id} in its field {field}"
            )));
        }
        let category = category_from(category)?;
        let hashes = Self::delete_by_owner(tx, id, category)?;
        let left = EndpointFilter {
            left_id: Some(id),
            ..Default::default()
        };
        let right = EndpointFilter {
            right_id: Some(id),
            ..Default::default()
        };
        match category {
            OwnerCategory::Component => {
                Self::assoc_delete(tx, SUPPLEMENTAL_ATTRIBUTE_TABLE, &left)?;
                Self::assoc_delete(tx, PARENT_CHILD_TABLE, &left)?;
                Self::assoc_delete(tx, PARENT_CHILD_TABLE, &right)?;
            }
            OwnerCategory::SupplementalAttribute => {
                Self::assoc_delete(tx, SUPPLEMENTAL_ATTRIBUTE_TABLE, &right)?;
            }
        }
        tx.prepare_cached("DELETE FROM owners WHERE id = ?1")?
            .execute(params![id])?;
        Ok(hashes)
    }

    /// Whether this store requires owners.
    pub fn owners_required(&self) -> Result<bool> {
        super::owners_required(&self.conn)
    }

    /// Make every time series and association name a registered owner, from
    /// now on and in every later open. See [`crate::Store::require_owners`].
    pub fn require_owners(&self) -> Result<()> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        if self.owners_required()? {
            return Ok(());
        }
        // SQLite ignores the pragma below inside a transaction, without saying
        // so: the store would look checked and not be.
        if !self.conn.is_autocommit() {
            return Err(TimeSeriesError::InvalidParameter(
                "require_owners cannot run inside a transaction".into(),
            ));
        }
        let unowned: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get(0),
        )?;
        if unowned {
            return Err(TimeSeriesError::UnregisteredOwner(
                "the store already has time series or associations whose owner is not \
                 registered: require owners before anything is added to it"
                    .into(),
            ));
        }
        self.conn.execute(
            "INSERT INTO catalog_options (name) VALUES ('require_owners')",
            [],
        )?;
        self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(())
    }

    pub fn get_owner(&self, id: i64) -> Result<Option<Owner>> {
        if !self.has_owners_table {
            return Ok(None);
        }
        let found = self
            .conn
            .prepare_cached("SELECT category, type, name FROM owners WHERE id = ?1")?
            .query_row(params![id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((category, owner_type, name)) = found else {
            return Ok(None);
        };
        let references = self
            .conn
            .prepare_cached(
                "SELECT field, target_id FROM owner_references WHERE owner_id = ?1
                 ORDER BY field, target_id",
            )?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(Some(Owner {
            id,
            category: category_from(category)?,
            owner_type,
            name,
            references,
        }))
    }

    /// The highest registered id, or `None` if there are no owners.
    pub fn max_owner_id(&self) -> Result<Option<i64>> {
        if !self.has_owners_table {
            return Ok(None);
        }
        Ok(self
            .conn
            .prepare_cached("SELECT MAX(id) FROM owners")?
            .query_row([], |r| r.get(0))?)
    }
}
