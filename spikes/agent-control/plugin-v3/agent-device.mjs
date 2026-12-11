// Throwaway spike: an agent-device provider plugin (plugin API version 3, as in
// agent-device 0.22.0) that drives a Linux-hosted iOS simulator through
// crabapple's WebDriver server.
//
// agent-device 0.22 no longer exports its hosted-WebDriver engine; each of its own
// provider plugins bundles a copy built from an unpublished package of its
// monorepo. Until this provider is built the same way, the spike borrows the copy
// inside @agent-device/testmu (MIT) by file path. That is a shortcut for a trial,
// not something to ship: the file is an internal build output and can change in
// any release.
//
// The server is found through the file `crabapple serve` records itself in
// (CRABAPPLE_ENDPOINT_FILE, else $XDG_RUNTIME_DIR/crabapple-serve.json), read again
// for every session, so the daemon outlives restarts of the server.

import { readFile } from 'node:fs/promises';

const PROVIDER = 'crabapple';
const LABEL = 'crabapple';
const ENGINE = new URL('../@agent-device/testmu/dist/runtime.mjs', import.meta.url);

// Every cloud provider profile flag. Only the app is read (agent-device passes the
// target of `open` in it); the rest mean nothing here and are refused.
const CONSUMED_FIELDS = ['providerApp'];
const PROFILE_FIELDS = [
  'providerApp', 'providerOsVersion', 'providerDeviceType', 'providerProject', 'providerBuild',
  'providerSessionName', 'providerDeviceOrientation', 'providerGeoLocation', 'providerTimezone',
  'providerAppiumVersion', 'providerLanguage', 'providerLocale', 'providerNetworkProfile',
  'providerCustomNetwork', 'providerNoResignApp', 'providerNetworkLogs', 'providerNetworkHosts',
  'awsProjectArn', 'awsDeviceArn', 'awsAppArn', 'awsRegion', 'awsInteractionMode',
];

const endpointFile = (env) =>
  env.CRABAPPLE_ENDPOINT_FILE ?? `${env.XDG_RUNTIME_DIR ?? '/tmp'}/crabapple-serve.json`;

/** The running server's WebDriver address and auth header, or null when none is recorded. */
async function server(env) {
  try {
    const { url, token } = JSON.parse(await readFile(endpointFile(env), 'utf8'));
    return {
      endpoint: new URL('wd/', url).href,
      headers: token ? { authorization: `Bearer ${token}` } : {},
    };
  } catch {
    return null;
  }
}

export default function crabapple(options = {}) {
  const deviceOf = (flags) => flags?.device ?? options.device;

  return {
    apiVersion: 3,
    contributes: [
      {
        kind: 'provider',
        provider: PROVIDER,
        credentials: { variables: [] },
        connection: {
          capabilities: {
            leaseKind: 'direct-device-provider',
            requiresAppAttachment: false,
            requiresRemoteDaemon: false,
            supportsArtifacts: false,
            supportsDeferredAppSelection: true,
            supportsDirectPortReverse: false,
            usesCloudWebDriverLease: true,
          },
          resolve: ({ flags }) => {
            const device = deviceOf(flags);
            return { profile: { leaseProvider: PROVIDER, platform: 'ios', ...(device ? { device } : {}) } };
          },
          verify: async ({ flags, env }) => {
            const device = deviceOf(flags);
            const found = await server(env);
            const answers = found
              ? await fetch(new URL('status', found.endpoint), {
                  headers: found.headers,
                  signal: AbortSignal.timeout(5000),
                })
                  .then((res) => res.ok)
                  .catch(() => false)
              : false;
            return {
              provider: PROVIDER,
              service: LABEL,
              verificationMessage: answers
                ? 'crabapple is running.'
                : 'crabapple is not running; start `crabapple serve` before opening a session.',
              device: { status: 'deferred', platform: 'ios', ...(device ? { name: device } : {}) },
              app: { status: 'deferred' },
            };
          },
        },
        setup: async (host) => {
          const { createCloudWebDriverRuntime } = await import(ENGINE.href);
          const runtime = await createCloudWebDriverRuntime({
            clientVersion: host.clientVersion,
            env: host.env,
            diagnostics: host.diagnostics,
            provider: PROVIDER,
            profileFields: {
              provider: PROVIDER,
              label: LABEL,
              fields: Object.fromEntries(
                PROFILE_FIELDS.map((field) => [field, CONSUMED_FIELDS.includes(field) ? 'consumed' : 'refused']),
              ),
            },
            platform: 'ios',
            deviceName: options.device ?? 'iPhone',
            // Replaced per session in prepareSession; the engine needs some address up front.
            endpoint: (await server(host.env))?.endpoint ?? 'http://127.0.0.1:9/',
            capabilityOverrides: {
              install: { support: 'supported', note: 'The app path must be readable on the machine that runs the WebDriver server.' },
              home: 'supported',
              appSwitcher: { support: 'supported', note: 'Opens the app switcher through x86sim.' },
              'clipboard.read': 'supported',
              'clipboard.write': 'supported',
            },
            prepareSession: async ({ req, base }) => {
              const device = deviceOf(req?.flags) ?? base.deviceName;
              const found = await server(host.env);
              if (!found)
                throw host.createError('COMMAND_FAILED', 'crabapple is not running.', {
                  hint: 'Start `crabapple serve`, then open the device again.',
                });
              return {
                ...base,
                endpoint: found.endpoint,
                headers: found.headers,
                deviceName: device,
                deviceId: `${PROVIDER}:${device}`,
                webdriverCapabilities: {
                  platformName: 'iOS',
                  'appium:automationName': 'XCUITest',
                  'appium:deviceName': device,
                },
              };
            },
          });
          return { runtime, platformModule: runtime.platformRuntimeModule };
        },
      },
    ],
  };
}
