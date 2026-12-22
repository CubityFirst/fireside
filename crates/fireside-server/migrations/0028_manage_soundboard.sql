-- MANAGE_SOUNDBOARD (bit 12) is new, split from MANAGE_EMOJI (bit 11), which covered both. Roles
-- with that one get both. Roles that have it through SERVER_MANAGEMENT or ADMINISTRATOR get the new
-- one the same way, so nothing is stored on them.
UPDATE roles SET permissions = permissions | 4096 WHERE permissions & 2048 != 0;
