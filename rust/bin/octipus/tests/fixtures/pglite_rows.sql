-- Rows added to a Node-migrated PGlite directory for the import test
-- (tests/embedded.rs, fixture pglite_data.tar.xz via make-pglite-fixture.sh):
-- tables with FORCE ROW LEVEL SECURITY, a vector, jsonb, arrays, timestamps,
-- 8-byte integers beyond 2^53 with a bigserial, and non-ASCII text.
INSERT INTO users (id, username, email, is_admin, preferences, created_at)
VALUES ('00000000-0000-4000-8000-000000000001', 'ada', 'ada@example.test', true,
        '{"theme": "dark", "langs": ["de", "en"]}', '2026-01-02 03:04:05.678+00');
INSERT INTO organizations (id, slug, name, created_by, metadata)
VALUES ('00000000-0000-4000-8000-000000000002', 'acme', 'Acme Größe ✓',
        '00000000-0000-4000-8000-000000000001', '{"tier": 2}');
INSERT INTO org_members (org_id, user_id, role)
VALUES ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001', 'owner');
INSERT INTO embeddings (id, source_id, content, model, purpose, content_sha256, embedding_version,
                        user_id, section_path, embedding)
VALUES ('00000000-0000-4000-8000-000000000003', 'doc-1', 'Hallo Welt — ünïcödé', 'fake', 'knowledge',
       repeat('a', 64), 'v1', '00000000-0000-4000-8000-000000000001', ARRAY['Intro', 'Teil 2'],
       array_fill(0.25::real, ARRAY[1024])::vector);
INSERT INTO kv_queue (queue, score, payload, created_at)
VALUES ('q', -9007199254740993, 'first', '2026-01-02 03:04:05+00'),
       ('q', 9223372036854775807, 'second', '2026-01-02 03:04:06+00');
