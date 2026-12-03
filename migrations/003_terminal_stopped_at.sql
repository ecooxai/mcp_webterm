ALTER TABLE terminals ADD COLUMN stopped_at INTEGER;

UPDATE terminals SET stopped_at = updated_at WHERE status = 'stopped';

CREATE INDEX terminals_stopped_at_idx ON terminals(stopped_at)
WHERE status = 'stopped';

CREATE TRIGGER terminals_record_stop
AFTER UPDATE OF status ON terminals
WHEN OLD.status <> NEW.status
BEGIN
    UPDATE terminals
    SET stopped_at = CASE WHEN NEW.status = 'stopped' THEN NEW.updated_at END
    WHERE id = NEW.id;
END;
