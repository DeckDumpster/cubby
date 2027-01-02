-- Channel and playlist policies whose videos have been fetched. Without a row the policy is shown
-- as not fetched yet. `whole` is set once every page has been read; until then the worker does not
-- stop at a video it already knows. Policies that already show videos keep no mark, and are read
-- whole once more.
CREATE TABLE policy_fetch(
    policy_id TEXT PRIMARY KEY REFERENCES allow_policies(id),
    whole INTEGER NOT NULL
);
INSERT INTO policy_fetch(policy_id, whole)
SELECT p.id, 0 FROM allow_policies p
WHERE p.kind <> 'video' AND EXISTS (SELECT 1 FROM allowed_videos a WHERE a.policy_id = p.id);
