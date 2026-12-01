/**
 * The data behind the drill-down components (`Drill`, `Deck`,
 * `CommandTable`): a card read high-level first, each layer one level deeper
 * (what → how → module → code), its sources linked at the end. A card's
 * `summary` and a layer's `body` are short trusted HTML (inline code, em, a,
 * ul). A source's or snippet's `rev` pins a commit or tag (default `main`),
 * shown shortened as a badge.
 */
import { REPO_URL } from '../../lib/nav';

export type SourceLink = { label: string; path: string; rev?: string };

export type Snippet = { title: string; lang: string; code: string; rev?: string };

export type Layer = { label: string; body: string; snippets?: Snippet[] };

export type Card = { id: string; title: string; summary: string; tag?: string; layers?: Layer[]; links?: SourceLink[] };

export function blobUrl(path: string, rev?: string): string {
  return `${REPO_URL}/blob/${rev ?? 'main'}/${path}`;
}

export function shortRev(rev: string): string {
  return /^[0-9a-f]{12,40}$/.test(rev) ? rev.slice(0, 7) : rev;
}
