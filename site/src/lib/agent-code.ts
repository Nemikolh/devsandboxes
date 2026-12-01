// Shiki transformer for per-agent fences (` ```toml agent="codex" `): the
// block only shows while that agent is picked, and its agent terms in the code
// (not the chrome) become buttons that open the agent picker. Runs after
// `codeChrome`, so the `.code-block` wrapper exists.
import type { Element, ElementContent, Root, RootContent } from 'hast';
import type { ShikiTransformer } from 'shiki';
import { type Agent, findAgent, termPattern } from './agents';
import { metaAttr, rawMeta } from './code-chrome';

export function agentRef(agent: Agent, text: string): Element {
  return {
    type: 'element',
    tagName: 'button',
    properties: {
      type: 'button',
      className: ['agent-ref'],
      dataAgentTint: agent.id,
      dataAgentMenu: '',
      ariaHaspopup: 'menu',
      title: 'Switch coding agent',
    },
    children: [{ type: 'text', value: text }],
  };
}

export function splitTerms(value: string, agent: Agent): ElementContent[] {
  const out: ElementContent[] = [];
  let last = 0;
  for (const m of value.matchAll(termPattern(agent))) {
    if (m.index > last) out.push({ type: 'text', value: value.slice(last, m.index) });
    out.push(agentRef(agent, m[0]));
    last = m.index + m[0].length;
  }
  if (last < value.length) out.push({ type: 'text', value: value.slice(last) });
  return out;
}

function wrapTerms(node: Element | Root, agent: Agent) {
  node.children = node.children.flatMap((child: RootContent): RootContent[] => {
    if (child.type === 'text') return splitTerms(child.value, agent);
    const cls = child.type === 'element' ? (child.properties.className as string[] | undefined) : undefined;
    if (child.type === 'element' && !cls?.includes('code-head') && !cls?.includes('code-foot'))
      wrapTerms(child, agent);
    return [child];
  });
}

export function agentCode(): ShikiTransformer {
  return {
    name: 'devsandboxes:agent-code',
    root(root) {
      const id = metaAttr(rawMeta(this.options.meta), 'agent');
      if (id === undefined) return;
      const agent = findAgent(id);
      if (!agent) throw new Error(`code fence: unknown agent="${id}"`);
      const block = root.children.find((n): n is Element => n.type === 'element');
      if (block) block.properties.dataAgentOnly = agent.id;
      wrapTerms(root, agent);
    },
  };
}
