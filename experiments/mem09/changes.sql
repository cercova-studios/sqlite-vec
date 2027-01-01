CREATE TABLE mem09_changes(seq INTEGER PRIMARY KEY, fact INTEGER NOT NULL);

CREATE TRIGGER mem09_ai AFTER INSERT ON memori_entity_fact BEGIN
  INSERT INTO mem09_changes(fact) VALUES(new.id);
  DELETE FROM mem09_changes WHERE seq <= (SELECT max(seq)-1024 FROM mem09_changes);
END;

CREATE TRIGGER mem09_au AFTER UPDATE ON memori_entity_fact BEGIN
  INSERT INTO mem09_changes(fact) VALUES(new.id);
  DELETE FROM mem09_changes WHERE seq <= (SELECT max(seq)-1024 FROM mem09_changes);
END;

CREATE TRIGGER mem09_ad AFTER DELETE ON memori_entity_fact BEGIN
  INSERT INTO mem09_changes(fact) VALUES(old.id);
  DELETE FROM mem09_changes WHERE seq <= (SELECT max(seq)-1024 FROM mem09_changes);
END;
