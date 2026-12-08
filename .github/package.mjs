import { execFileSync } from 'node:child_process'
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'

const platform = process.argv[2]
if (!['macos', 'windows'].includes(platform)) throw new Error('Expected macos or windows')

const name = 'Longa'
const metadata = JSON.parse(execFileSync('cargo', ['+stable', 'metadata', '--no-deps', '--locked', '--format-version', '1'], { encoding: 'utf8' }))
const version = metadata.packages.find(pkg => pkg.name === 'longa').version
const target = metadata.target_directory
const assets = resolve('assets')
const destination = join(target, 'release-assets')
const staging = mkdtempSync(join(tmpdir(), 'longa-package-'))
const input = join(staging, 'input')
const output = join(staging, 'output')
const macos = platform === 'macos'
const format = macos ? 'dmg' : 'nsis'
const triple = macos ? 'universal-apple-darwin' : 'x86_64-pc-windows-msvc'
const file = macos ? name : name + '.exe'
const config = {
  productName: name,
  identifier: 'io.github.gui-ying233.Longa',
  description: '网易云音乐播放器',
  publisher: 'gui-ying233',
  version,
  targetTriple: triple,
  binariesDir: input,
  outDir: output,
  binaries: [{ path: file, main: true }],
  resources: [join(assets, 'netease-api-license.txt')],
  icons: [join(assets, macos ? 'Longa.icns' : 'Longa.ico')],
}

function run(command, args, extraEnv = {}) {
  execFileSync(command, args, { stdio: 'inherit', env: { ...process.env, ...extraEnv } })
}

function prepareMac() {
  const catalog = join(staging, 'catalog')
  mkdirSync(catalog)
  run('xcrun', ['actool', join(assets, 'Longa.icon'), '--compile', catalog,
    '--platform', 'macosx', '--target-device', 'mac', '--minimum-deployment-target', '26.0',
    '--app-icon', name, '--output-partial-info-plist', join(catalog, 'IconInfo.plist')])
  run('lipo', ['-create', ...['aarch64-apple-darwin', 'x86_64-apple-darwin'].map(arch => join(target, arch, 'release', 'longa')),
    '-output', join(input, file)])
  config.resources.push({ src: join(catalog, 'Assets.car'), target: 'Assets.car' })
  config.macos = {
    minimumSystemVersion: '13.0',
    infoPlistPath: join(assets, 'Info.plist'),
    entitlements: join(assets, 'Automation.plist'),
    signingIdentity: process.env.LONGA_MACOS_SIGNING_IDENTITY || '-',
  }
}

function prepareWindows() {
  copyFileSync(join(target, triple, 'release', 'longa.exe'), join(input, file))
  const signCommand = process.env.LONGA_WINDOWS_SIGN_COMMAND?.trim()
  const certificateThumbprint = process.env.LONGA_WINDOWS_CERTIFICATE_THUMBPRINT?.trim()
  if (signCommand && certificateThumbprint) throw new Error('Choose one Windows signing method')
  if (signCommand && !signCommand.split(' ').includes('%1')) {
    throw new Error('LONGA_WINDOWS_SIGN_COMMAND must include %1 as a separate argument')
  }
  if (certificateThumbprint && (process.platform !== 'win32' || !/^[a-f0-9]{40}$/i.test(certificateThumbprint))) {
    throw new Error('A Windows signing certificate must be identified by its 40-digit hex thumbprint')
  }
  config.windows = signCommand ? { signCommand } : certificateThumbprint ? {
    certificateThumbprint,
    digestAlgorithm: 'sha256',
    tsp: true,
    timestampUrl: 'http://timestamp.digicert.com',
  } : undefined
  config.nsis = {
    template: resolve('.github/installer.nsi'),
    installerIcon: join(assets, 'Longa.ico'),
    languages: ['SimpChinese', 'English'],
  }
}

function verifyMac(installer) {
  const mount = join(staging, 'mount')
  mkdirSync(mount)
  run('hdiutil', ['verify', '-quiet', installer])
  run('hdiutil', ['attach', '-quiet', '-nobrowse', '-readonly', '-mountpoint', mount, installer])
  try {
    const app = join(mount, name + '.app')
    run('codesign', ['--verify', '--strict', '--deep', app])
    const archs = execFileSync('lipo', ['-archs', join(app, 'Contents', 'MacOS', name)], { encoding: 'utf8' }).trim().split(/\s+/)
    if (!archs.includes('x86_64') || !archs.includes('arm64')) throw new Error('The macOS app is not universal')
    if (process.env.APPLE_API_KEY_PATH) run('xcrun', ['stapler', 'validate', app])
  } finally {
    run('hdiutil', ['detach', '-quiet', mount])
  }
  if (config.macos.signingIdentity === '-') return 'Ad-hoc'
  return process.env.APPLE_API_KEY_PATH ? 'Developer ID, notarized' : 'Developer ID'
}

function verifyWindows(installer) {
  if (!config.windows) return 'Unsigned'
  if (process.platform === 'win32') {
    run('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', `
      foreach ($path in @($env:LONGA_SIGNED_APP, $env:LONGA_SIGNED_INSTALLER)) {
        if ((Get-AuthenticodeSignature -LiteralPath $path).Status -ne 'Valid') {
          throw "Invalid Authenticode signature for $path"
        }
      }
    `], { LONGA_SIGNED_APP: join(input, file), LONGA_SIGNED_INSTALLER: installer })
  }
  return 'Authenticode'
}

try {
  mkdirSync(input)
  mkdirSync(output)
  if (macos) prepareMac()
  else prepareWindows()
  const require = createRequire(import.meta.url)
  const pkg = require.resolve('@crabnebula/packager/package.json')
  const cli = join(dirname(pkg), JSON.parse(readFileSync(pkg, 'utf8')).bin.packager)
  run(process.execPath, [cli, '--config', JSON.stringify(config), '--formats', format])
  const produced = readdirSync(output).filter(entry => entry.endsWith(macos ? '.dmg' : '-setup.exe'))
  if (produced.length !== 1) throw new Error(`Expected a single ${format} installer`)
  const installer = join(output, produced[0])
  const signing = macos ? verifyMac(installer) : verifyWindows(installer)
  mkdirSync(destination, { recursive: true })
  const suffix = macos ? 'mac-universal.dmg' : 'windows-x64-setup.exe'
  copyFileSync(installer, join(destination, `${name}-${version}-${suffix}`))
  writeFileSync(join(destination, `${platform}-signing.txt`), signing + '\n')
} finally {
  rmSync(staging, { recursive: true, force: true })
}
