# Tables

These functions read and write the rows of a
[database](../../../database/intro.md) table by the table's primary key,
treating the table as a key-value store.
A table's primary key is its primary sort key, given by the `-orderby` option
of [`super db create`](../../../command/db.md#super-db-create) or the
`ORDER BY` clause of [`CREATE TABLE`](../../statements/create-table.md).
[put](put.md) returns a [ref](../../types/ref.md) to the row it puts, which
[deref](deref.md) resolves to the row, and [resolve](resolve.md) replaces
every ref in a value with its row.
