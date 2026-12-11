// Throwaway spike: an agent-device provider plugin (plugin API version 2, as in
// agent-device 0.21.41) that points its hosted-WebDriver engine at wd-bridge,
// which drives a Linux-hosted iOS simulator.
//
// Options (config.json `plugins["agent-device-crabapple"].options`) or environment:
//   endpoint / CRABAPPLE_WEBDRIVER_URL   wd-bridge's address (default http://127.0.0.1:7392/)
//   device                               the device a session gets without --device

const PROVIDER = 'crabapple';
const LABEL = 'crabapple';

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

export default function crabapple(options = {}) {
  const endpointOf = (env) => options.endpoint ?? env.CRABAPPLE_WEBDRIVER_URL ?? 'http://127.0.0.1:7392/';
  const deviceOf = (flags) => flags?.device ?? options.device;

  return {
    apiVersion: 2,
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
        const status = await fetch(new URL('status', endpointOf(env)), { signal: AbortSignal.timeout(5000) })
          .then((res) => res.ok)
          .catch(() => false);
        return {
          provider: PROVIDER,
          service: LABEL,
          verificationMessage: status
            ? `wd-bridge answers at ${endpointOf(env)}.`
            : `wd-bridge does not answer at ${endpointOf(env)}; start it before opening a session.`,
          device: { status: 'deferred', platform: 'ios', ...(device ? { name: device } : {}) },
          app: { status: 'deferred' },
        };
      },
    },
    setup: (host) => ({
      webDriver: {
        provider: PROVIDER,
        profileFields: {
          provider: PROVIDER,
          label: LABEL,
          fields: Object.fromEntries(PROFILE_FIELDS.map((field) => [field, CONSUMED_FIELDS.includes(field) ? 'consumed' : 'refused'])),
        },
        platform: 'ios',
        deviceName: options.device ?? 'iPhone',
        endpoint: endpointOf(host.env),
        capabilityOverrides: {
          install: { support: 'supported', note: 'The app path must be readable on the machine that runs wd-bridge.' },
          home: 'supported',
          appSwitcher: { support: 'supported', note: 'Opens the app switcher through x86sim.' },
          'clipboard.read': 'supported',
          'clipboard.write': 'supported',
        },
        prepareSession: async ({ req, base }) => {
          const device = deviceOf(req?.flags) ?? base.deviceName;
          return {
            ...base,
            deviceName: device,
            deviceId: `${PROVIDER}:${device}`,
            webdriverCapabilities: {
              platformName: 'iOS',
              'appium:automationName': 'XCUITest',
              'appium:deviceName': device,
            },
          };
        },
      },
    }),
  };
}
