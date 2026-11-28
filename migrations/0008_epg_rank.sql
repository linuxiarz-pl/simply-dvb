-- Which EIT table an over-the-air event came from, so a weaker table cannot wipe out a
-- stronger one: 3 = schedule of the tuned multiplex (0x50–0x5F), 2 = schedule of another
-- multiplex (0x60–0x6F), 1 = present/following of the tuned multiplex (0x4E),
-- 0 = present/following of another multiplex (0x4F). Existing rows count as schedule.
ALTER TABLE epg_events ADD COLUMN ota_rank INTEGER NOT NULL DEFAULT 3;
