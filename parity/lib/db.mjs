// Database helpers: apply the migration corpus exactly like
// platforms/node/src/migrate.ts, and export or import table rows so every
// target starts from the same state.

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';

export const applyMigrations = (dbPath, migrationsDir) => {
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA foreign_keys = ON');
    db.exec('CREATE TABLE IF NOT EXISTS _migrations (name TEXT PRIMARY KEY)');
    const applied = new Set(db.prepare('SELECT name FROM _migrations').all().map(r => r.name));
    for (const file of readdirSync(migrationsDir).filter(f => f.endsWith('.sql')).toSorted()) {
      if (applied.has(file)) continue;
      db.exec('BEGIN');
      try {
        db.exec(readFileSync(join(migrationsDir, file), 'utf8'));
        db.prepare('INSERT INTO _migrations (name) VALUES (?)').run(file);
        db.exec('COMMIT');
      } catch (error) {
        try { db.exec('ROLLBACK'); } catch { /* already rolled back */ }
        throw new Error(`apply migration ${file}`, { cause: error });
      }
    }
  } finally {
    db.close();
  }
};

const encodeValue = value => {
  if (value instanceof Uint8Array) return { $bytes: Buffer.from(value).toString('base64') };
  if (typeof value === 'bigint') return { $bigint: value.toString() };
  return value;
};

const decodeValue = value => {
  if (value !== null && typeof value === 'object') {
    if ('$bytes' in value) return Buffer.from(value.$bytes, 'base64');
    if ('$bigint' in value) return BigInt(value.$bigint);
  }
  return value;
};

const userTables = db => db
  .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT IN ('_migrations', 'sqlite_stat1') ORDER BY name")
  .all()
  .map(r => r.name);

/** Every row of every table, in rowid order, as JSON-safe values. */
export const exportRows = dbPath => {
  const db = new DatabaseSync(dbPath, { readOnly: true, readBigInts: true });
  try {
    const out = {};
    for (const table of userTables(db)) {
      const rows = db.prepare(`SELECT * FROM "${table}"`).all();
      if (rows.length === 0) continue;
      out[table] = rows.map(row => Object.fromEntries(Object.entries(row).map(([k, v]) => [k, encodeValue(narrow(v))])));
    }
    return out;
  } finally {
    db.close();
  }
};

// readBigInts keeps 64-bit integers exact; shrink the ones that fit a double.
const narrow = v => (typeof v === 'bigint' && v >= BigInt(Number.MIN_SAFE_INTEGER) && v <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(v) : v);

/**
 * Replaces the rows of every table named in `rows` (migration seed rows
 * included) so the database holds exactly the exported state.
 */
export const importRows = (dbPath, rows) => {
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA foreign_keys = OFF');
    db.exec('BEGIN');
    for (const table of userTables(db)) {
      db.exec(`DELETE FROM "${table}"`);
    }
    for (const [table, tableRows] of Object.entries(rows)) {
      for (const row of tableRows) {
        const columns = Object.keys(row);
        const sql = `INSERT INTO "${table}" (${columns.map(c => `"${c}"`).join(', ')}) VALUES (${columns.map(() => '?').join(', ')})`;
        db.prepare(sql).run(...columns.map(c => decodeValue(row[c])));
      }
    }
    db.exec('COMMIT');
    db.exec('PRAGMA foreign_keys = ON');
    const violations = db.prepare('PRAGMA foreign_key_check').all();
    if (violations.length > 0) throw new Error(`seed rows violate foreign keys: ${JSON.stringify(violations.slice(0, 5))}`);
  } finally {
    db.close();
  }
};
