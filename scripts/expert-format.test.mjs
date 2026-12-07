import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  expertDhcpField,
  expertMaskField,
  expertMetricField,
  formatDhcp,
  formatMask,
  formatMetric,
} from '../src/format.js';

test('masque inconnu affiche N/A, jamais /24', () => {
  for (const value of [null, undefined, '', '/24', 24, '255.255.255.0/24']) {
    const rendered = formatMask(value);
    assert.equal(rendered, 'N/A');
    assert.ok(!rendered.includes('/24'));
  }
  assert.equal(formatMask('255.255.255.0'), '255.255.255.0');
  assert.equal(formatMask('255.255.255.128'), '255.255.255.128');
});

test('DHCP explicite et inconnu', () => {
  assert.equal(formatDhcp(false), 'Non');
  assert.equal(formatDhcp(true), 'Oui');
  assert.equal(formatDhcp(null), 'N/A');
  assert.equal(formatDhcp(undefined), 'N/A');
  assert.equal(formatDhcp('false'), 'N/A');
});

test('métrique inconnue affiche N/A, zéro explicite affiche 0', () => {
  assert.equal(formatMetric(null), 'N/A');
  assert.equal(formatMetric(undefined), 'N/A');
  assert.equal(formatMetric(''), 'N/A');
  assert.equal(formatMetric(' '), 'N/A');
  assert.equal(formatMetric(0), '0');
  assert.equal(formatMetric('0'), '0');
  assert.equal(formatMetric(' 0 '), '0');
  assert.equal(formatMetric(100), '100');
});

test('champs HTML du mode Expert sans valeurs inventées', () => {
  const unknown = { subnet_mask: null, dhcp_enabled: null, routing_metric: null };

  const mask = expertMaskField(unknown);
  assert.match(mask, />N\/A<\/span>/);
  assert.ok(!mask.includes('/24'));

  const dhcp = expertDhcpField(unknown);
  assert.match(dhcp, />N\/A<\/span>/);
  assert.ok(!dhcp.includes('Non'));

  const metric = expertMetricField(unknown);
  assert.match(metric, />N\/A<\/span>/);
  assert.ok(!metric.includes('>0<'));

  assert.match(expertMaskField({ subnet_mask: '255.255.255.0' }), />255\.255\.255\.0<\/span>/);
  assert.match(expertDhcpField({ dhcp_enabled: false }), />\u274c Non<\/span>/);
  assert.match(expertDhcpField({ dhcp_enabled: true }), />\u2705 Oui<\/span>/);
  assert.match(expertMetricField({ routing_metric: 0 }), />0<\/span>/);
  assert.match(expertMetricField({ routing_metric: ' ' }), />N\/A<\/span>/);
});
