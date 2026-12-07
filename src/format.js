// Formatage pur du mode Expert: aucun accès DOM, testé par `npm test`.
const MASK_OCTETS = 4;
const MAX_OCTET = 255;

export function formatMask(value) {
  if (value == null) {
    return 'N/A';
  }
  const text = String(value).trim();
  const octets = text.split('.');
  if (octets.length !== MASK_OCTETS) {
    return 'N/A';
  }
  const valid = octets.every(octet => /^\d{1,3}$/.test(octet) && Number(octet) <= MAX_OCTET);
  return valid ? text : 'N/A';
}

function dhcpDisplay(value) {
  if (value === true) {
    return { label: 'Oui', icon: '\u2705 ' };
  }
  if (value === false) {
    return { label: 'Non', icon: '\u274c ' };
  }
  return { label: 'N/A', icon: '' };
}

export function formatDhcp(value) {
  return dhcpDisplay(value).label;
}

export function formatMetric(value) {
  if (typeof value !== 'number' && typeof value !== 'string') {
    return 'N/A';
  }
  const text = String(value).trim();
  if (text === '') {
    return 'N/A';
  }
  if (typeof value === 'string' && !/^\d+$/.test(text)) {
    return 'N/A';
  }
  const metric = Number(text);
  if (!Number.isInteger(metric) || metric < 0) {
    return 'N/A';
  }
  return String(metric);
}

function fieldHtml(label, value) {
  return '<div class="expert-field"><span class="expert-label">' + label
    + '</span><span class="expert-value">' + value + '</span></div>';
}

export function expertMaskField(detail) {
  return fieldHtml('Masque', formatMask(detail.subnet_mask));
}

export function expertDhcpField(detail) {
  const { label, icon } = dhcpDisplay(detail.dhcp_enabled);
  return fieldHtml('DHCP', icon + label);
}

export function expertMetricField(detail) {
  return fieldHtml('M\u00e9trique', formatMetric(detail.routing_metric));
}
