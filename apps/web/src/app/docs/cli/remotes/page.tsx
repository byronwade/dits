import { Metadata } from "next";
import Link from "next/link";
import { DocPageHeader } from "@/components/doc-page-header";
import { Callout } from "@/components/ui/callout";
import { CodeBlock } from "@/components/ui/code-block";
import { generateMetadata as genMeta } from "@/lib/seo";

export const metadata: Metadata = genMeta({
  title: "Dits Remote Commands - Alpha Status",
  description:
    "Configure a local remote, preview an incoming branch and receive verified objects from a trusted source.",
  canonical: "https://dits.byronwade.com/docs/cli/remotes",
});

export default function RemoteCommandsPage() {
  return (
    <div className="prose dark:prose-invert max-w-none">
      <DocPageHeader
        eyebrow="CLI Reference"
        title="Remote commands: alpha status"
        description="Source builds support local clones, local pushes and experimental one-way transfers from trusted sources. Check your installed version with dits sync --help."
      />

      <Callout type="warning" title="A transfer can update working files" className="not-prose my-6">
        Receiving into the current branch or pushing to a checked-out branch can
        change files at the destination. Back up first. The HTTP server has no
        authentication. Keep <code>dits serve</code> on loopback or an isolated
        network you trust.
      </Callout>

      <h2>Remote configuration</h2>
      <p>
        A remote name points to a path or URL. Adding or renaming it only edits
        the configuration.
      </p>
      <CodeBlock
        language="bash"
        code={`dits remote add origin /path/to/another-repository
dits remote list
dits remote get-url origin
dits remote set-url origin /new/local/path
dits remote rename origin archive
dits remote remove archive`}
      />
      <p>
        Configuration is stored as JSON in <code>.dits/remotes</code>. If that file
        is malformed, repair or restore it before using a named remote.
      </p>

      <h2>Local clone</h2>
      <p>
        <code>clone</code> currently accepts a repository on the local filesystem.
        Network URLs are rejected with a nonzero exit status.
      </p>
      <CodeBlock
        language="bash"
        code={`dits clone /path/to/source-repository destination
dits clone --help`}
      />

      <h2>Inspect an incoming branch</h2>
      <p>
        <code>sync</code> and <code>pull</code> receive one branch from a trusted
        local path or HTTP(S) source. They require a fast-forward. Preview the
        change, then choose a fresh branch name to keep working files untouched.
      </p>
      <CodeBlock
        language="bash"
        code={`dits remote add review /path/to/another-repository
dits sync review main --into review-main --dry-run
dits sync review main --into review-main --json`}
      />
      <p>
        To import only the objects reachable from the source HEAD, use{" "}
        <code>dits fetch-objects &lt;source&gt;</code>. This leaves branch tips
        and working files unchanged.
      </p>
      <h2>Local pushes and limits</h2>
      <p>
        <code>dits push</code> can fast-forward a branch at a local path.
        Network push, network clone and <code>dits fetch</code> remain disabled.
        See the <Link href="/docs/roadmap">roadmap</Link> for planned collaboration work.
      </p>
    </div>
  );
}
