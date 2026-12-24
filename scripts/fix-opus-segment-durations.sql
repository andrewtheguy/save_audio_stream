-- Corrects the last segment of sessions recorded before 0.5.3: when the session ended inside an
-- Opus frame, duration_samples left that frame out. Run it on a receiver's show database, after
-- updating the recorder and syncing what the old one recorded:
--
--   psql --no-psqlrc --single-transaction --set ON_ERROR_STOP=1 \
--     --file scripts/fix-opus-segment-durations.sql <database>
--
-- It prints each segment it changes, with the old and new duration. Running it again changes nothing.

DO $$
BEGIN
    IF (SELECT value FROM metadata WHERE key = 'audio_format') IS DISTINCT FROM 'opus' THEN
        RAISE EXCEPTION 'not an Opus show database';
    END IF;
END
$$;

-- 960 samples for each packet, stored as a 2-byte little-endian length and its data
CREATE FUNCTION pg_temp.opus_samples(audio bytea) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    position int := 0;
    samples bigint := 0;
BEGIN
    WHILE position < length(audio) LOOP
        position := position + 2 + get_byte(audio, position) + 256 * get_byte(audio, position + 1);
        samples := samples + 960;
    END LOOP;
    IF position <> length(audio) THEN
        RAISE EXCEPTION 'truncated Opus packet';
    END IF;
    RETURN samples;
END
$$;

WITH undercounted AS (
    SELECT id, duration_samples AS old_duration
    FROM segments
    WHERE id IN (SELECT max(id) FROM segments GROUP BY section_id)
        AND duration_samples + 960 = pg_temp.opus_samples(audio_data)
)
UPDATE segments
SET duration_samples = old_duration + 960
FROM undercounted
WHERE segments.id = undercounted.id
RETURNING segments.id, old_duration, duration_samples AS new_duration;

DROP FUNCTION pg_temp.opus_samples(bytea);
