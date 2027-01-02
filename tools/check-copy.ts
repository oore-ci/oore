import { readdir, readFile } from 'node:fs/promises'
import path from 'node:path'

export interface CopyRule {
  id: string
  pattern: RegExp
  message: string
}

export interface CopyViolation {
  file: string
  line: number
  rule: string
  match: string
  message: string
}

export const COPY_RULES: ReadonlyArray<CopyRule> = [
  {
    id: 'us-english-behaviour',
    pattern: /\bbehaviours?\b/gi,
    message: 'Use US English spelling ("behavior").',
  },
  {
    id: 'us-english-colour',
    pattern: /\bcolours?\b/gi,
    message: 'Use US English spelling ("color").',
  },
  {
    id: 'us-english-licence',
    pattern: /\blicences?\b/gi,
    message: 'Use US English spelling ("license").',
  },
  {
    id: 'us-english-recognise',
    pattern: /\brecognis(?:e|ed|es|ing)\b/gi,
    message: 'Use US English spelling ("recognize").',
  },
  {
    id: 'us-english-cancelled',
    pattern: /\bcancelled\b/gi,
    message: 'Use US English spelling ("canceled").',
  },
  {
    id: 'us-english-any-more',
    pattern: /\bany more\b/gi,
    message: 'Use US English spelling ("anymore").',
  },
  {
    id: 'stale-oore-file',
    pattern: /\bOore file\b/g,
    message: 'Use "pipeline file" or `.oore.yaml` instead of "Oore file".',
  },
  {
    id: 'stale-android-builder',
    pattern: /\bAndroid builder\b/g,
    message: 'Use "Android runner" instead of "Android builder".',
  },
  {
    id: 'stale-web-app',
    pattern: /\bin the web app\b/gi,
    message:
      'Use "in the web UI" instead of "in the web app" (see shared/brand/BRAND.md).',
  },
  {
    id: 'stale-ui-tab',
    pattern: /\*\*(?:Stores|Credentials)\*\*\s+tab\b/g,
    message:
      'Use "**Releases** tab" for store connections and "**Settings > Signing files**" for signing.',
  },
  {
    id: 'leaked-html-entity',
    pattern: /&lt;/g,
    message:
      'Wrap angle-bracket placeholders in backticks instead of using `&lt;`.',
  },
  {
    id: 'no-contractions',
    pattern:
      /\b(?:can|don|doesn|didn|isn|aren|wasn|weren|won|wouldn|couldn|shouldn|haven|hasn|hadn)'t\b/gi,
    message:
      'Avoid contractions in user-facing copy (see shared/brand/BRAND.md).',
  },
  {
    id: 'no-exclamation-marks',
    pattern: /[A-Za-z0-9]!/g,
    message:
      'Avoid exclamation marks in user-facing copy (see shared/brand/BRAND.md).',
  },
]

function stripInlineCodeAndUrls(line: string): string {
  // Remove inline code spans (`...`), HTML comments, and URLs
  return line
    .replace(/<!--.*?-->/g, '')
    .replace(/`[^`]*`/g, '')
    .replace(/https?:\/\/\S+/g, '')
}

export function checkMarkdownCopy(
  file: string,
  content: string,
  rules: ReadonlyArray<CopyRule> = COPY_RULES,
): Array<CopyViolation> {
  const violations: Array<CopyViolation> = []
  const lines = content.split('\n')
  let inFence = false
  let inIgnoreBlock = false

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i]
    const trimmed = raw.trim()

    if (/^```/.test(trimmed)) {
      inFence = !inFence
      continue
    }
    if (inFence) continue

    if (trimmed.includes('copy-check:ignore-start')) {
      inIgnoreBlock = true
      continue
    }
    if (trimmed.includes('copy-check:ignore-end')) {
      inIgnoreBlock = false
      continue
    }
    if (inIgnoreBlock || trimmed.includes('copy-check:ignore')) continue

    const text = stripInlineCodeAndUrls(raw)
    for (const rule of rules) {
      rule.pattern.lastIndex = 0
      let match: RegExpExecArray | null
      while ((match = rule.pattern.exec(text)) !== null) {
        violations.push({
          file,
          line: i + 1,
          rule: rule.id,
          match: match[0],
          message: rule.message,
        })
      }
    }
  }

  return violations
}

async function listMatchingFiles(
  rootDir: string,
  relDir: string,
  extensions: ReadonlyArray<string>,
): Promise<Array<string>> {
  const absDir = path.join(rootDir, relDir)
  const entries = await readdir(absDir, { withFileTypes: true })
  return entries
    .filter(
      (entry) =>
        entry.isFile() && extensions.some((ext) => entry.name.endsWith(ext)),
    )
    .map((entry) => path.join(relDir, entry.name))
    .sort()
}

export async function collectCopyTargets(
  rootDir: string,
): Promise<Array<string>> {
  const staticTargets = [
    'README.md',
    'CONTRIBUTING.md',
    'SUPPORT.md',
    'SECURITY.md',
    'shared/brand/BRAND.md',
    'contracts/reference/oore-yaml-v2.mdx',
    'contracts/reference/webhooks.mdx',
    '.github/ISSUE_TEMPLATE/config.yml',
  ]

  const [adrs, guides, issueTemplates] = await Promise.all([
    listMatchingFiles(rootDir, 'docs/adr', ['.md']),
    listMatchingFiles(rootDir, 'contracts/guides', ['.md']),
    listMatchingFiles(rootDir, '.github/ISSUE_TEMPLATE', ['.md']),
  ])

  return [...staticTargets, ...adrs, ...guides, ...issueTemplates]
}

async function main() {
  const rootDir = process.argv[2]
    ? path.resolve(process.argv[2])
    : process.cwd()
  const targets = await collectCopyTargets(rootDir)
  const violations: Array<CopyViolation> = []

  for (const relPath of targets) {
    const content = await readFile(path.join(rootDir, relPath), 'utf8')
    violations.push(...checkMarkdownCopy(relPath, content))
  }

  if (violations.length > 0) {
    for (const v of violations) {
      console.error(
        `${v.file}:${v.line}: [${v.rule}] "${v.match}" — ${v.message}`,
      )
    }
    console.error(
      `\nFound ${violations.length} copy issue${violations.length === 1 ? '' : 's'}. See shared/brand/BRAND.md.`,
    )
    process.exit(1)
  }

  console.log(
    `Checked ${targets.length} documentation files; no copy issues found.`,
  )
}

if (import.meta.main) await main()
