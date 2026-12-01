import GithubSlugger from 'github-slugger';
import { describe, expect, it } from 'vitest';
import { slugSource } from './heading-anchors';

const slug = (text: string) => new GithubSlugger().slug(slugSource(text));

describe('slugSource', () => {
  it('drops the trailing space an inline component leaves, which would slug to `x-`', () => {
    expect(slug('Experimental ')).toBe('experimental');
  });

  it('drops leading punctuation, which would slug to `-variables`', () => {
    expect(slug('${…} variables')).toBe('variables');
  });
});
