-- CocoIndex Code was removed: drop its managed MCP server from `mcp.servers`.
UPDATE "settings" SET "value" = (
  SELECT COALESCE(jsonb_agg(e ORDER BY i), '[]'::jsonb)::text
  FROM jsonb_array_elements("value"::jsonb) WITH ORDINALITY AS s(e, i)
  WHERE e->>'id' IS DISTINCT FROM 'cocoindex-code')
WHERE "key" = 'mcp.servers' AND "value_type" = 'json'
  AND CASE WHEN pg_input_is_valid("value", 'jsonb') THEN jsonb_typeof("value"::jsonb) = 'array'
    AND "value"::jsonb @> '[{"id": "cocoindex-code"}]' ELSE false END;
