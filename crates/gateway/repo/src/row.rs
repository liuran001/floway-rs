//! Rows read by the names of their columns.

use std::cell::{Cell, RefCell};

use rusqlite::types::{FromSql, ValueRef};
use rusqlite::{Error, Result, Statement};

/// Where the columns of a statement are, in the order its rows are read in.
/// rusqlite looks through the names for every column of every row.
#[derive(Default)]
pub struct Columns(RefCell<Vec<(&'static str, usize)>>);

impl Columns {
    pub fn row<'r>(&'r self, row: &'r rusqlite::Row<'r>) -> Row<'r> {
        Row {
            row,
            columns: self,
            reads: Cell::new(0),
        }
    }
}

pub struct Row<'r> {
    row: &'r rusqlite::Row<'r>,
    columns: &'r Columns,
    reads: Cell<usize>,
}

/// What names a column: its place or its name.
pub trait ColumnRef {
    fn place(&self, row: &Row<'_>) -> Result<usize>;
}

impl ColumnRef for usize {
    fn place(&self, _: &Row<'_>) -> Result<usize> {
        Ok(*self)
    }
}

impl ColumnRef for &'static str {
    fn place(&self, row: &Row<'_>) -> Result<usize> {
        let read = row.reads.get();
        row.reads.set(read + 1);
        let mut known = row.columns.0.borrow_mut();
        if let Some((name, place)) = known.get(read)
            && std::ptr::eq(*name, *self)
        {
            return Ok(*place);
        }
        let statement: &Statement<'_> = row.row.as_ref();
        let place = (0..statement.column_count())
            .find(|at| statement.column_name(*at).is_ok_and(|name| name == *self))
            .ok_or_else(|| Error::InvalidColumnName((*self).to_owned()))?;
        match known.get_mut(read) {
            Some(known) => *known = (self, place),
            None => {
                // A row that read fewer columns than the one before it leaves no gap.
                debug_assert_eq!(known.len(), read);
                known.push((self, place));
            }
        }
        Ok(place)
    }
}

impl Row<'_> {
    pub fn column_count(&self) -> usize {
        let statement: &Statement<'_> = self.row.as_ref();
        statement.column_count()
    }

    pub fn get<C: ColumnRef, T: FromSql>(&self, column: C) -> Result<T> {
        self.row.get(column.place(self)?)
    }

    pub fn get_ref<C: ColumnRef>(&self, column: C) -> Result<ValueRef<'_>> {
        self.row.get_ref(column.place(self)?)
    }
}
