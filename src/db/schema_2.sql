-- Migration 2: who wrote a gallery's description. AI text may fill a gallery
-- description only while staff have not written one.
ALTER TABLE galleries ADD COLUMN description_source TEXT NOT NULL DEFAULT 'staff'
    CHECK (description_source IN ('staff', 'ai'));
