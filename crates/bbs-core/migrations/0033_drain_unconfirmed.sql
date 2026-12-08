-- Why an agent's runner cannot confirm it finished, as it last reported; NULL
-- when it can. Restart preparation shows it beside the agent.
ALTER TABLE agent_drain_targets ADD COLUMN unconfirmed TEXT;
