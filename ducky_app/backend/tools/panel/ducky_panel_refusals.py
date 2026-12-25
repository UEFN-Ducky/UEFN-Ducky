"""Why Ducky doesn't send an agent's message or seat its member: the words the agent reads."""

WORK_ALONE = (
    "Not sent: on a team plan you work your sub plan alone, like a sub-agent, and send no "
    "messages. Tick your points with ducky_plan_update_node; ticking the last one tells your "
    "lead. If you need something only another agent or the person can give, end your turn "
    "with one line: BLOCKED: <what you need>."
)

LEAD_USES_PLAN = (
    "Not sent: your members get their work from the plan, not from messages. Add or change their "
    "points (ducky_plan_add_node / ducky_plan_update_node); Ducky hands the change to the member "
    "when its current turn ends. If it must change course now, send it with ducky_agent_send(urgent=true): it reads "
    "that at its next step. To stop one, use ducky_agent_stop. Then end your turn and wait."
)

LEAD_NEEDS_PLAN = (
    "Not sent: your team works from your plan and you have none yet. Write it first with "
    "ducky_create_plan, one sub plan per member assigned to its chat id (seat members with "
    "ducky_group_invite): assigning a sub plan starts its member."
)
