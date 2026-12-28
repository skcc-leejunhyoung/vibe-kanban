import {
  useEffect,
  useMemo,
  useState,
  type ComponentPropsWithoutRef,
} from 'react';
import { useQuery } from '@tanstack/react-query';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import rehypeHighlight from 'rehype-highlight';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize, { defaultSchema } from 'rehype-sanitize';
import { openExternalUrl } from '@vibe/ui/lib/open-url';
import { isGitHubProxyImageUrl } from '@vibe/ui/lib/githubImageMarkdown';
import { fetchGitHubImage } from '@/shared/lib/remoteApi';
import { cn } from '@/shared/lib/utils';
import { MermaidDiagram } from './MermaidDiagram';

/**
 * Private-repo GitHub images (attachments, repository files) 404 without the
 * viewer's GitHub session, so fall back to the authenticated Vibe image proxy
 * when the direct load fails. A proxied image already cached (remount) is
 * shown without retrying the failing direct URL.
 */
function MarkdownImage({ src, ...props }: ComponentPropsWithoutRef<'img'>) {
  const [directLoadFailed, setDirectLoadFailed] = useState(false);
  const proxied = useQuery({
    queryKey: ['github-image', src],
    queryFn: async () => {
      const image = await fetchGitHubImage(src!);
      // Opened in its own tab, an SVG runs its scripts: with this app's origin
      // from a blob: URL, with none from a data: URL.
      return image.type.startsWith('image/svg')
        ? `data:image/svg+xml,${encodeURIComponent(await image.text())}`
        : image;
    },
    enabled: directLoadFailed && !!src && isGitHubProxyImageUrl(src),
    staleTime: Infinity,
    retry: false,
  });
  const [objectUrl, setObjectUrl] = useState<string>();
  useEffect(() => {
    if (!(proxied.data instanceof Blob)) return;
    const url = URL.createObjectURL(proxied.data);
    setObjectUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [proxied.data]);

  return (
    <img
      className="max-w-full rounded-sm"
      {...props}
      src={proxied.data instanceof Blob ? objectUrl : (proxied.data ?? src)}
      alt={props.alt}
      onError={() => setDirectLoadFailed(true)}
    />
  );
}

interface MarkdownPreviewProps {
  content: string;
  theme: 'light' | 'dark';
  className?: string;
  allowRemoteImages?: boolean;
}

const remarkPlugins = [remarkGfm];
const rehypePlugins: ComponentPropsWithoutRef<
  typeof ReactMarkdown
>['rehypePlugins'] = [
  rehypeRaw,
  [rehypeSanitize, defaultSchema],
  rehypeHighlight,
];

export function MarkdownPreview({
  content,
  theme,
  className,
  allowRemoteImages = true,
}: MarkdownPreviewProps) {
  const components = useMemo(
    () => ({
      h1: ({ children, ...props }: ComponentPropsWithoutRef<'h1'>) => (
        <h1
          className="text-xl font-bold text-high mb-4 mt-6 pb-2 border-b border-border first:mt-0"
          {...props}
        >
          {children}
        </h1>
      ),
      h2: ({ children, ...props }: ComponentPropsWithoutRef<'h2'>) => (
        <h2
          className="text-lg font-semibold text-high mb-3 mt-5 pb-1.5 border-b border-border first:mt-0"
          {...props}
        >
          {children}
        </h2>
      ),
      h3: ({ children, ...props }: ComponentPropsWithoutRef<'h3'>) => (
        <h3 className="text-base font-semibold text-high mb-2 mt-4" {...props}>
          {children}
        </h3>
      ),
      h4: ({ children, ...props }: ComponentPropsWithoutRef<'h4'>) => (
        <h4 className="text-sm font-semibold text-high mb-2 mt-3" {...props}>
          {children}
        </h4>
      ),
      h5: ({ children, ...props }: ComponentPropsWithoutRef<'h5'>) => (
        <h5 className="text-sm font-medium text-high mb-1 mt-3" {...props}>
          {children}
        </h5>
      ),
      h6: ({ children, ...props }: ComponentPropsWithoutRef<'h6'>) => (
        <h6 className="text-sm font-medium text-low mb-1 mt-3" {...props}>
          {children}
        </h6>
      ),
      p: ({ children, ...props }: ComponentPropsWithoutRef<'p'>) => (
        <p className="text-sm text-normal mb-3 leading-relaxed" {...props}>
          {children}
        </p>
      ),
      a: ({ children, href, ...props }: ComponentPropsWithoutRef<'a'>) => (
        <a
          {...props}
          href={href}
          className="text-brand hover:text-brand-hover hover:underline"
          onClick={(e) => {
            // Open in the web-app (PWA) window instead of the system default
            // browser, matching the rest of the app's external-link behavior.
            if (href) {
              e.preventDefault();
              openExternalUrl(href);
            }
          }}
        >
          {children}
        </a>
      ),
      ul: ({
        children,
        className,
        ...props
      }: ComponentPropsWithoutRef<'ul'>) => (
        <ul
          className={cn(
            'pl-6 mb-3 text-sm text-normal space-y-1',
            // GFM task lists (`- [ ] foo`) get a checkbox instead of a bullet.
            !className?.includes('contains-task-list') && 'list-disc',
            className
          )}
          {...props}
        >
          {children}
        </ul>
      ),
      ol: ({
        children,
        className,
        ...props
      }: ComponentPropsWithoutRef<'ol'>) => (
        <ol
          className={cn(
            'pl-6 mb-3 text-sm text-normal space-y-1',
            // GFM task lists (`1. [ ] foo`) get a checkbox instead of a number.
            !className?.includes('contains-task-list') && 'list-decimal',
            className
          )}
          {...props}
        >
          {children}
        </ol>
      ),
      li: ({
        children,
        className,
        ...props
      }: ComponentPropsWithoutRef<'li'>) => (
        <li className={cn('leading-relaxed', className)} {...props}>
          {children}
        </li>
      ),
      blockquote: ({
        children,
        ...props
      }: ComponentPropsWithoutRef<'blockquote'>) => (
        <blockquote
          className="border-l-2 border-border pl-base text-low italic mb-3"
          {...props}
        >
          {children}
        </blockquote>
      ),
      table: ({ children, ...props }: ComponentPropsWithoutRef<'table'>) => (
        <div className="overflow-auto mb-3">
          <table className="w-full text-sm border-collapse" {...props}>
            {children}
          </table>
        </div>
      ),
      thead: ({ children, ...props }: ComponentPropsWithoutRef<'thead'>) => (
        <thead className="bg-panel" {...props}>
          {children}
        </thead>
      ),
      th: ({ children, ...props }: ComponentPropsWithoutRef<'th'>) => (
        <th
          className="text-left font-semibold text-high p-2 border border-border"
          {...props}
        >
          {children}
        </th>
      ),
      td: ({ children, ...props }: ComponentPropsWithoutRef<'td'>) => (
        <td className="p-2 border border-border text-normal" {...props}>
          {children}
        </td>
      ),
      hr: (props: ComponentPropsWithoutRef<'hr'>) => (
        <hr className="border-border my-4" {...props} />
      ),
      img: (props: ComponentPropsWithoutRef<'img'>) =>
        allowRemoteImages ? (
          <MarkdownImage key={props.src} {...props} />
        ) : (
          <span>{props.alt}</span>
        ),
      pre: ({ children, ...props }: ComponentPropsWithoutRef<'pre'>) => {
        // When a mermaid code block is rendered, the code component returns
        // <MermaidDiagram> but react-markdown still wraps it in <pre>.
        // Detect this and render a plain wrapper instead.
        const child = Array.isArray(children) ? children[0] : children;
        if (
          child &&
          typeof child === 'object' &&
          'props' in child &&
          child.props?.className &&
          /language-mermaid/.test(child.props.className)
        ) {
          return <>{children}</>;
        }
        return (
          <pre
            className="text-xs p-base rounded-sm bg-panel overflow-auto mb-3 font-ibm-plex-mono"
            {...props}
          >
            {children}
          </pre>
        );
      },
      code: ({
        className: codeClassName,
        children,
        ...props
      }: ComponentPropsWithoutRef<'code'>) => {
        const match = /language-(\w+)/.exec(codeClassName || '');
        const language = match?.[1];
        const codeString = String(children).replace(/\n$/, '');

        // Mermaid diagrams
        if (language === 'mermaid') {
          return (
            <MermaidDiagram
              chart={codeString}
              theme={theme}
              isolated={!allowRemoteImages}
            />
          );
        }

        // All code elements: fenced blocks get styling from the <pre> wrapper,
        // inline code gets styling via the wrapper div's CSS selector.
        return (
          <code className={cn(codeClassName, 'font-ibm-plex-mono')} {...props}>
            {children}
          </code>
        );
      },
      input: ({
        type,
        checked,
        ...props
      }: ComponentPropsWithoutRef<'input'>) => {
        if (type === 'checkbox') {
          return (
            <input
              type="checkbox"
              checked={checked}
              readOnly
              className="mr-2 mt-0.5"
              {...props}
            />
          );
        }
        return <input type={type} checked={checked} {...props} />;
      },
    }),
    [theme, allowRemoteImages]
  );

  return (
    <div
      className={cn(
        'markdown-preview',
        // Inline code styling: targets <code> not inside <pre> (i.e. not fenced blocks)
        '[&_:not(pre)>code]:text-xs [&_:not(pre)>code]:px-1.5 [&_:not(pre)>code]:py-0.5 [&_:not(pre)>code]:rounded-sm [&_:not(pre)>code]:bg-panel [&_:not(pre)>code]:text-high',
        className
      )}
    >
      <ReactMarkdown
        remarkPlugins={remarkPlugins}
        rehypePlugins={rehypePlugins}
        components={components}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
}
