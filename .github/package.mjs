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
const macos = platform === 'macos'
const format = macos ? 'app' : 'nsis'
const file = macos ? name : name + '.exe'
const macTargets = [
  { triple: 'aarch64-apple-darwin', suffix: 'mac-arm64.dmg', archs: ['arm64'] },
  { triple: 'x86_64-apple-darwin', suffix: 'mac-x64.dmg', archs: ['x86_64'] },
]
const config = {
  productName: name,
  identifier: 'io.github.gui-ying233.Longa',
  description: '网易云音乐播放器',
  publisher: 'gui-ying233',
  version,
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
  config.resources.push({ src: join(catalog, 'Assets.car'), target: 'Assets.car' })
  config.macos = {
    minimumSystemVersion: '13.0',
    infoPlistPath: join(assets, 'Info.plist'),
    entitlements: join(assets, 'Automation.plist'),
    signingIdentity: process.env.LONGA_MACOS_SIGNING_IDENTITY || '-',
  }
  const tools = join(staging, 'dmg-tools')
  run('python3', ['-m', 'venv', tools])
  run(join(tools, 'bin', 'python'), [
    '-m', 'pip', '--isolated', '--disable-pip-version-check', 'install', '--no-user', 'dmgbuild==2.0.0',
  ])
  return join(tools, 'bin', 'dmgbuild')
}

function prepareWindows() {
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
    headerImage: join(assets, 'installer-header.bmp'),
    languages: ['SimpChinese', 'English'],
  }
}

function makeDmg(dmgbuild, output) {
  const layout = join(output, 'layout.json')
  const installer = join(output, `${name}.dmg`)
  writeFileSync(layout, JSON.stringify({
    title: name,
    icon: join(assets, 'Longa.icns'),
    background: join(assets, 'installer-dmg.png'),
    format: 'UDZO',
    'icon-size': 96,
    'text-size': 13,
    window: { size: { width: 520, height: 300 } },
    contents: [
      { path: join(output, `${name}.app`), type: 'file', x: 145, y: 112 },
      { path: '/Applications', type: 'link', x: 375, y: 112 },
    ],
  }))
  run(dmgbuild, ['-s', layout, name, installer])
  const identity = config.macos.signingIdentity
  run('codesign', ['--sign', identity, ...(identity === '-' ? [] : ['--timestamp']), installer])
  return installer
}

function verifyMac(installer, expected) {
  const mount = mkdtempSync(join(staging, 'mount-'))
  run('hdiutil', ['verify', '-quiet', installer])
  run('codesign', ['--verify', '--strict', installer])
  run('hdiutil', ['attach', '-quiet', '-nobrowse', '-readonly', '-mountpoint', mount, installer])
  try {
    const app = join(mount, name + '.app')
    run('codesign', ['--verify', '--strict', '--deep', app])
    const archs = execFileSync('lipo', ['-archs', join(app, 'Contents', 'MacOS', name)], { encoding: 'utf8' }).trim().split(/\s+/)
    if (archs.length !== expected.length || !expected.every(arch => archs.includes(arch))) {
      throw new Error(`Expected ${expected.join(', ')} in ${installer}, found ${archs.join(', ')}`)
    }
    if (process.env.APPLE_API_KEY_PATH) run('xcrun', ['stapler', 'validate', app])
  } finally {
    run('hdiutil', ['detach', '-quiet', mount])
  }
  if (config.macos.signingIdentity === '-') return 'Ad-hoc'
  return process.env.APPLE_API_KEY_PATH ? 'Developer ID, notarized' : 'Developer ID'
}

function verifyWindows(installer, input) {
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

function packageInstaller(cli, { triple, suffix, archs }, dmgbuild) {
  const input = join(staging, triple, 'input')
  const output = join(staging, triple, 'output')
  mkdirSync(input, { recursive: true })
  mkdirSync(output)
  if (triple === 'universal-apple-darwin') {
    const binaries = macTargets.map(({ triple }) => join(target, triple, 'release', 'longa'))
    run('lipo', ['-create', ...binaries, '-output', join(input, file)])
  } else {
    copyFileSync(join(target, triple, 'release', macos ? 'longa' : 'longa.exe'), join(input, file))
  }
  const options = { ...config, targetTriple: triple, binariesDir: input, outDir: output }
  run(process.execPath, [cli, '--config', JSON.stringify(options), '--formats', format])
  let installer
  if (dmgbuild) {
    installer = makeDmg(dmgbuild, output)
  } else {
    const produced = readdirSync(output).filter(entry => entry.endsWith('-setup.exe'))
    if (produced.length !== 1) throw new Error('Expected a single NSIS installer')
    installer = join(output, produced[0])
  }
  const signing = macos ? verifyMac(installer, archs) : verifyWindows(installer, input)
  copyFileSync(installer, join(destination, `${name}-${version}-${suffix}`))
  return signing
}

try {
  const require = createRequire(import.meta.url)
  const pkg = require.resolve('@crabnebula/packager/package.json')
  const cli = join(dirname(pkg), JSON.parse(readFileSync(pkg, 'utf8')).bin.packager)
  mkdirSync(destination, { recursive: true })
  const dmgbuild = macos ? prepareMac() : undefined
  if (!macos) prepareWindows()
  const installers = macos ? [...macTargets] : [
    { triple: 'x86_64-pc-windows-msvc', suffix: 'windows-x64-setup.exe' },
  ]
  if (macos) {
    const suffix = 'mac-universal.dmg'
    if (process.env.LONGA_LEGACY_MAC_UPDATE === 'true') {
      installers.push({ triple: 'universal-apple-darwin', suffix, archs: ['arm64', 'x86_64'] })
    } else {
      rmSync(join(destination, `${name}-${version}-${suffix}`), { force: true })
    }
  }
  const signatures = new Set(installers.map(installer => packageInstaller(cli, installer, dmgbuild)))
  if (signatures.size !== 1) throw new Error('Inconsistent installer signing status')
  writeFileSync(join(destination, `${platform}-signing.txt`), [...signatures][0] + '\n')
} finally {
  rmSync(staging, { recursive: true, force: true })
}
