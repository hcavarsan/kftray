import { describe, expect, it } from 'vitest'

import type { SshProvider, StoredConfig } from '@/types'

import type { ConfigDraft } from './types'
import {
  applyDraftChange,
  fetchErrorText,
  toConfig,
  toDraft,
  validateDraft,
} from './utils'

const draft: ConfigDraft = {
  context: 'ctx',
  kubeconfig: '/kube/a',
  namespace: 'ns',
  remote_port: '8080',
  service: 'svc',
  target: 'app=web',
  workload_type: 'service',
}

describe('applyDraftChange', () => {
  it('clears everything below a kubeconfig change', () => {
    expect(applyDraftChange(draft, { kubeconfig: '/kube/b' })).toMatchObject({
      context: '',
      kubeconfig: '/kube/b',
      namespace: '',
      remote_port: '',
      service: '',
      target: '',
    })
  })

  it('keeps namespace out of a context change only when unchanged', () => {
    expect(applyDraftChange(draft, { context: 'other' })).toMatchObject({
      context: 'other',
      namespace: '',
      remote_port: '',
      service: '',
      target: '',
    })
    expect(applyDraftChange(draft, { context: 'ctx' })).toEqual(draft)
  })

  it('clears the target and port on namespace and workload changes but keeps context', () => {
    for (const change of [
      { namespace: 'x' },
      { workload_type: 'pod' },
    ] as const) {
      expect(applyDraftChange(draft, change)).toMatchObject({
        context: 'ctx',
        remote_port: '',
        service: '',
        target: '',
      })
    }
  })

  it('clears only the port on service or target changes', () => {
    expect(applyDraftChange(draft, { service: 'other' })).toMatchObject({
      namespace: 'ns',
      remote_port: '',
      service: 'other',
      target: 'app=web',
    })
    expect(applyDraftChange(draft, { target: 'app=x' })).toMatchObject({
      remote_port: '',
      service: 'svc',
      target: 'app=x',
    })
  })

  it('lets explicit values in the same change win over the cascade', () => {
    expect(
      applyDraftChange(draft, { namespace: 'x', remote_port: '9000' }),
    ).toMatchObject({ namespace: 'x', remote_port: '9000', service: '' })
  })

  it('does not touch the port for unrelated changes', () => {
    expect(applyDraftChange(draft, { alias: 'a' }).remote_port).toBe('8080')
  })
})

describe('toConfig for expose', () => {
  const exposeDraft: ConfigDraft = {
    alias: 'db',
    exposure_type: 'cluster',
    local_port: '5432',
    namespace: 'ns',
    workload_type: 'expose',
  }

  it('saves a tcp cluster expose with its protocol', () => {
    const config = toConfig({ ...exposeDraft, exposure_protocol: 'tcp' }, null)

    expect(config).toMatchObject({
      exposure_protocol: 'tcp',
      exposure_type: 'cluster',
    })
  })

  it('treats a draft without exposure type as cluster for tcp', () => {
    const config = toConfig(
      { ...exposeDraft, exposure_protocol: 'tcp', exposure_type: undefined },
      null,
    )

    expect(config).toMatchObject({ exposure_protocol: 'tcp' })
  })

  it('leaves the protocol out for http', () => {
    expect(
      toConfig({ ...exposeDraft, exposure_protocol: 'http' }, null),
    ).toHaveProperty('exposure_protocol', undefined)
    expect(toConfig(exposeDraft, null)).toHaveProperty(
      'exposure_protocol',
      undefined,
    )
  })

  it('never sends tcp for a public expose', () => {
    const config = toConfig(
      { ...exposeDraft, exposure_protocol: 'tcp', exposure_type: 'public' },
      null,
    )

    expect(config).toHaveProperty('exposure_protocol', undefined)
  })

  it('saves https and the CA file for the local app', () => {
    const config = toConfig(
      {
        ...exposeDraft,
        exposure_local_ca_cert: '/certs/ca.pem',
        exposure_local_scheme: 'https',
      },
      null,
    )

    expect(config).toMatchObject({
      exposure_local_ca_cert: '/certs/ca.pem',
      exposure_local_scheme: 'https',
    })
  })

  it('drops local https and the CA file for http and tcp', () => {
    const http = toConfig(
      { ...exposeDraft, exposure_local_ca_cert: '/certs/ca.pem' },
      null,
    )
    const tcp = toConfig(
      {
        ...exposeDraft,
        exposure_local_ca_cert: '/certs/ca.pem',
        exposure_local_scheme: 'https',
        exposure_protocol: 'tcp',
      },
      null,
    )

    for (const config of [http, tcp]) {
      expect(config).toHaveProperty('exposure_local_scheme', undefined)
      expect(config).toHaveProperty('exposure_local_ca_cert', undefined)
    }
  })
})

describe('toDraft', () => {
  it('opens an imported expose config without exposure type as a valid cluster expose', () => {
    const imported: StoredConfig = {
      alias: 'internal-api',
      context: 'ctx',
      domain_enabled: true,
      id: 7,
      kubeconfig: 'default',
      local_address: '127.0.0.1',
      local_port: 8080,
      namespace: 'dev',
      protocol: 'tcp',
      workload_type: 'expose',
    }

    const opened = toDraft(imported)

    expect(opened.exposure_type).toBe('cluster')
    expect(validateDraft(opened)).toEqual({})
  })

  it('keeps the exposure type a config already has', () => {
    const imported: StoredConfig = {
      alias: 'web',
      exposure_type: 'public',
      id: 8,
      local_port: 8080,
      workload_type: 'expose',
    }

    expect(toDraft(imported).exposure_type).toBe('public')
  })
})

describe('ssh-port-forward drafts', () => {
  const provider: SshProvider = {
    instance: ' jumper ',
    project: 'my-project',
    type: 'gcp-bastion',
    zone: 'us-central1-b',
  }
  const sshDraft: ConfigDraft = {
    alias: 'lynn-proxy',
    local_port: '8080',
    remote_address: 'proxy.internal',
    remote_port: '80',
    ssh_provider: provider,
    workload_type: 'ssh-port-forward',
  }

  it('saves the provider as tcp without kubernetes fields', () => {
    const config = toConfig(
      { ...sshDraft, context: 'ctx', namespace: 'ns', protocol: 'udp' },
      null,
    )

    expect(config).toMatchObject({
      local_port: 8080,
      protocol: 'tcp',
      remote_address: 'proxy.internal',
      remote_port: 80,
      ssh_provider: {
        instance: 'jumper',
        project: 'my-project',
        type: 'gcp-bastion',
        zone: 'us-central1-b',
      },
      workload_type: 'ssh-port-forward',
    })
    expect(config.context).toBeUndefined()
    expect(config.namespace).toBeUndefined()
    expect(config.kubeconfig).toBeUndefined()
  })

  it('needs the destination but no context or namespace', () => {
    expect(validateDraft(sshDraft)).toEqual({})
    expect(
      validateDraft({ ...sshDraft, remote_address: '', remote_port: '' }),
    ).toEqual({
      remote_address: 'Remote host is required',
      remote_port: 'Enter a port from 1 to 65535',
    })
  })

  it('reports the first invalid provider field', () => {
    const errors = validateDraft({
      ...sshDraft,
      ssh_provider: { ...provider, zone: 'central' },
    })

    expect(errors.ssh_provider).toBe(
      'GCP zone "central" is not valid (example: us-central1-b)',
    )
  })

  it('rejects a provider this version does not know', () => {
    const errors = validateDraft({
      ...sshDraft,
      ssh_provider: JSON.parse('{"type":"aws-ssm"}'),
    })

    expect(errors.ssh_provider).toBe('This SSH provider needs a newer kftray')
  })
})

describe('fetchErrorText', () => {
  it('keeps the reason the backend gave for a failed fetch', () => {
    expect(
      fetchErrorText(
        'Error fetching namespaces',
        'Failed to list namespaces: Unauthorized',
      ),
    ).toBe('Error fetching namespaces: Failed to list namespaces: Unauthorized')
  })

  it('reads the message of a thrown error', () => {
    expect(
      fetchErrorText('Error fetching pods', new Error('connection refused')),
    ).toBe('Error fetching pods: connection refused')
  })
})
