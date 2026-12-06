---
name: writing-migrations
description: (no description)
disable-model-invocation: true
---

# GENERATING DATABASE MIGRATIONS

This repository uses PostgreSQL. To update the database schema:

**IMPORTANT: You MUST follow these steps in order. Do not skip ahead!**

1. **FIRST: Get the diff** - Run `git diff --merge-base main -- schema/crdb/dbinit.sql` to see what changes need to be migrated. This shows you the exact schema changes to implement.

2. **Create migration folder** - Create a new folder under schema/crdb, using the provided name or a short descriptive name. Use existing folder names as examples.

3. **Write migration files** - Based on the diff from step 1, write migration files in order:
   - Use `up01.sql`, `up02.sql` etc. (zero-padded) if you have more than 10 files
   - Use `up1.sql`, `up2.sql` etc. if you have 10 or fewer files
   - One statement per file!
   - For ALTER TABLE with multiple columns, you can add them all in one statement
   - When adding NOT NULL columns to existing tables, add temporary defaults, then remove them in later migration files
   - Use `IF NOT EXISTS` for idempotency where supported

4. **Update dbinit.sql version** - Bump the version number at the end of `schema/crdb/dbinit.sql`.

5. **Update SCHEMA_VERSION** - In `nexus/db-model/src/schema_versions.rs`, bump SCHEMA_VERSION.

6. **Add to KNOWN_VERSIONS** - In `nexus/db-model/src/schema_versions.rs`, add the new version to KNOWN_VERSIONS list.

7. **Test the migration** - Run `cargo nextest run -p omicron-nexus schema` to verify that the migration is correct.

**Common Issues:**
- Don't guess table names - use the diff from step 1 to find the correct table
- When adding constraints, always use `IF NOT EXISTS` for idempotency
- For columns with defaults in migration but not in final schema, add the defaults during migration then remove them
- Don't skip step 1 - always run the diff command first to understand what needs to be migrated
- Don't create migration files before seeing the actual changes that need to be implemented

**Additional Rule for Data Migration Tests:**
When creating a migration that affects existing data (like adding columns to existing tables), also add a data migration test in `nexus/tests/integration_tests/schema.rs`:
- Add `before_X_0_0` function to create test data in the old format
- Add `after_X_0_0` function to verify the migration worked correctly
- Add the version to the `get_migration_checks()` map
- This ensures old rows can be migrated smoothly in production

Consult schema/crdb/README.adoc for more information.
