const GITHUB_ATTACHMENT_PATH_PREFIX = '/user-attachments/assets/';

// Supports escaped brackets and backslashes in Markdown image alt text.
export const IMAGE_MARKDOWN_PATTERN = /!\[((?:\\.|[^\]])*)\]\(([^)]+)\)/;

function getHtmlAttribute(tag: string, name: string): string | null {
  const attribute = new RegExp(
    `\\s${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s>]+))`,
    'i'
  );
  const match = tag.match(attribute);
  return match?.[1] ?? match?.[2] ?? match?.[3] ?? null;
}

function isGitHubAttachmentUrl(src: string): boolean {
  try {
    const url = new URL(src);
    return (
      url.protocol === 'https:' &&
      url.hostname === 'github.com' &&
      url.pathname.startsWith(GITHUB_ATTACHMENT_PATH_PREFIX)
    );
  } catch {
    return false;
  }
}

const GITHUB_REPOSITORY_FILE_PATH = /^\/[^/]+\/[^/]+\/(?:blob|raw)\/[^/]+\/./;

/**
 * GitHub image URLs the authenticated `/v1/github/image` proxy can fetch:
 * uploaded attachments and (private) repository files.
 */
export function isGitHubProxyImageUrl(src: string): boolean {
  if (isGitHubAttachmentUrl(src)) return true;
  try {
    const url = new URL(src);
    return (
      url.protocol === 'https:' &&
      (url.hostname === 'raw.githubusercontent.com' ||
        (url.hostname === 'github.com' &&
          GITHUB_REPOSITORY_FILE_PATH.test(url.pathname)))
    );
  } catch {
    return false;
  }
}

export function escapeMarkdownImageAltText(altText: string): string {
  return altText
    .replaceAll('\\', '\\\\')
    .replaceAll('[', '\\[')
    .replaceAll(']', '\\]');
}

export function unescapeMarkdownImageAltText(altText: string): string {
  return altText.replace(/\\(.)/g, (match, character) =>
    character === '[' || character === ']' || character === '\\'
      ? character
      : match
  );
}

/**
 * GitHub emits uploaded issue images as raw HTML rather than Markdown. Lexical's
 * Markdown importer deliberately treats raw HTML as text, so normalize only the
 * trusted GitHub attachment form to the image syntax our editor understands.
 */
export function normalizeGitHubImageHtml(markdown: string): string {
  return markdown.replace(/<img\b[^>]*>/gi, (tag) => {
    const src = getHtmlAttribute(tag, 'src');
    if (!src || !isGitHubAttachmentUrl(src)) {
      return tag;
    }

    const altText = getHtmlAttribute(tag, 'alt') ?? 'Image';
    return `![${escapeMarkdownImageAltText(altText)}](${src})`;
  });
}
