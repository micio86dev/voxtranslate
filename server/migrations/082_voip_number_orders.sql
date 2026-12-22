-- 082 — numbers stuck in `ordering`.
-- An order the carrier answered with a word we did not know was stored as `ordering`, a state
-- no sweep ever looks at again: paid for, and never usable. Hand the ones with an order to the
-- sweep that asks the carrier; it settles them from the carrier's own answer.
DO $$
BEGIN
    IF to_regclass('voip_numbers') IS NOT NULL THEN
        UPDATE voip_numbers
           SET status = 'pending_regulatory', regulatory_next_check_at = now(), updated_at = now()
         WHERE status = 'ordering' AND provider_sub_order_id IS NOT NULL;
    END IF;
END $$;
