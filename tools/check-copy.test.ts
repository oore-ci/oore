import { describe, expect, test } from 'bun:test'
import { checkMarkdownCopy } from './check-copy'

describe('checkMarkdownCopy', () => {
  test('flags UK English spellings in prose', () => {
    const violations = checkMarkdownCopy(
      'doc.md',
      'The colour and behaviour were cancelled; we did not recognise licences any more.',
    )
    expect(violations.map((v) => v.rule)).toEqual([
      'us-english-behaviour',
      'us-english-colour',
      'us-english-licence',
      'us-english-recognise',
      'us-english-cancelled',
      'us-english-any-more',
    ])
  })

  test('ignores fenced code blocks and inline code spans', () => {
    const content = [
      'Use `cancelled` or `Oore file` inside code.',
      '```yaml',
      '# behaviour and colour are ignored in code blocks!',
      '```',
      'Clean US English prose.',
    ].join('\n')

    expect(checkMarkdownCopy('doc.md', content)).toEqual([])
  })

  test('flags banned terms, contractions, and exclamation marks', () => {
    const content = [
      'Start the Android builder today!',
      'Edit the Oore file on the **Stores** tab.',
      "This doesn't work with AuthKey_&lt;ID>.p8.",
    ].join('\n')

    const rules = checkMarkdownCopy('doc.md', content).map((v) => v.rule)
    expect(rules).toContain('stale-android-builder')
    expect(rules).toContain('no-exclamation-marks')
    expect(rules).toContain('stale-oore-file')
    expect(rules).toContain('stale-ui-tab')
    expect(rules).toContain('no-contractions')
    expect(rules).toContain('leaked-html-entity')
  })

  test('honors copy-check:ignore markers', () => {
    const content = [
      '| Good | Bad | <!-- copy-check:ignore -->',
      '<!-- copy-check:ignore-start -->',
      '| Start build | Oops! Something went wrong. |',
      '<!-- copy-check:ignore-end -->',
    ].join('\n')

    expect(checkMarkdownCopy('doc.md', content)).toEqual([])
  })
})
