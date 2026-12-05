import { execFileSync } from 'node:child_process'
import { copyFile, mkdir, chmod } from 'node:fs/promises'
import { join, resolve } from 'node:path'
const root = resolve(import.meta.dirname, '..')
const executable = process.platform === 'win32' ? 'rg.exe' : 'rg'
// SUBSTRATE_RG picks a specific binary, such as the portable one from
// scripts/install-ci-ripgrep.sh; otherwise use the first rg on PATH.
const path = process.env.SUBSTRATE_RG || execFileSync(process.platform === 'win32' ? 'where' : 'which', [executable], { encoding: 'utf8' }).trim().split('\n')[0]
if (!path) throw new Error('Install ripgrep before packaging Substrate')

// A bundled binary must run on Macs without Homebrew, so it may link only to
// macOS system libraries. Homebrew's ripgrep links to its PCRE2 dylib.
if (process.platform === 'darwin') {
  const libraries = execFileSync('otool', ['-L', path], { encoding: 'utf8' })
    .split('\n').slice(1).map(line => line.trim().split(' ')[0]).filter(Boolean)
  const foreign = libraries.filter(library => !library.startsWith('/usr/lib/') && !library.startsWith('/System/Library/'))
  if (foreign.length) {
    console.error(`${path} links to libraries that other Macs may not have:\n  ${foreign.join('\n  ')}`)
    console.error('Download the portable ripgrep build and package with it:\n  bash scripts/install-ci-ripgrep.sh\n  SUBSTRATE_RG=<path it prints> npm run dist:mac')
    process.exit(1)
  }
}

const target = join(root, 'resources/bin', executable)
await mkdir(join(root, 'resources/bin'), { recursive: true })
await copyFile(path, target)
await chmod(target, 0o755)
console.log(`Prepared ripgrep for the desktop bundle from ${path}`)
