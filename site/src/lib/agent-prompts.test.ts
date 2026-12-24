import { describe, expect, it } from 'vitest';
import { AGENT_PROMPTS, buildAgentPrompt } from './agent-prompts';
import { AGENTS, fillAgent } from './agents';

describe('buildAgentPrompt', () => {
  it('frames the steps with the shared skill, specifics, validate and safety items', () => {
    const prompt = buildAgentPrompt({ summary: 'X.', goal: 'Set up X.', steps: ['Edit A.', 'Edit B.'], verify: ['Run C.'] });
    const lines = prompt.split('\n');
    expect(lines[0]).toBe('Set up X.');
    expect(lines[1]).toBe('');
    expect(lines[2]).toMatch(/^1\. Read the devsandbox-cli and config-toml-spec skills/);
    expect(lines[2]).toContain('https://github.com/Nemikolh/devsandboxes/tree/main/skills');
    expect(lines[3]).toMatch(/^2\. Work out the specifics yourself.*Ask me only for what you cannot determine\.$/);
    expect(lines[4]).toBe('3. Edit A.');
    expect(lines[5]).toBe('4. Edit B.');
    expect(lines[6]).toMatch(/^5\. Validate with `devsandbox ls`/);
    expect(lines[7]).toBe('6. Run C.');
    expect(lines[8]).toMatch(/^7\. Ask me before anything destructive: devsandbox rm, gc, rebuild --force/);
    expect(lines).toHaveLength(9);
  });
});

describe('AGENT_PROMPTS', () => {
  it('quick-start keeps the logins out of the config and leaves them to the user', () => {
    const prompt = buildAgentPrompt(AGENT_PROMPTS['quick-start']);
    for (const id of ['gh', 'claude-code', 'codex']) expect(prompt).toContain(`ghcr.io/devsandboxes/features/${id}:1`);
    expect(prompt).toContain('Put no token, and no env var or mount for a login, in the config.');
    const order = ['npm i -g devsandboxes', 'Validate with `devsandbox ls`', 'devsandbox login github', 'Start an instance with', 'codex login --device-auth'];
    const at = order.map((step) => prompt.indexOf(step));
    expect(at).toEqual([...at].sort((a, b) => a - b));
    expect(at).not.toContain(-1);
  });

  it.each(Object.entries(AGENT_PROMPTS))('%s has no placeholder once copied, it is pasted as is', (_, spec) => {
    for (const agent of AGENTS) {
      expect(fillAgent(buildAgentPrompt(spec), agent)).not.toMatch(/<[^>\n]*>/);
    }
  });
});
