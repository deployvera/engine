'use strict';
const test = require('node:test');
const assert = require('node:assert');
const { fold, entries, search } = require('../../src/admin/kolay.js');

test('Turkish letters match their plain forms, both ways', () => {
  assert.equal(fold('IİıiŞşÇçĞğÖöÜü'), 'iiiisscc' + 'ggoouu');
});

test('the index finds apps, domains, tabs, actions and customers', () => {
  const list = entries({
    pages: [['İşlem geçmişi', '/audit']],
    apps: [{ i: 'sise-api', k: 'app', h: ['Şişe.example.com'], t: ['logs', 'environment'], a: ['deploy'] }],
    customers: [['DV1', 'a@b.co']],
  });
  const urls = (q) => search(list, q, 10).map((e) => e.url);
  assert.deepEqual(urls('gecmisi'), ['/audit']);
  assert.ok(urls('ŞİŞE').includes('/workloads/sise-api'));
  assert.ok(urls('sise.example').includes('/workloads/sise-api'));
  assert.deepEqual(urls('yayinla sise'), ['/workloads/sise-api#deploy']);
  assert.deepEqual(urls('sise ortam'), ['/workloads/sise-api?tab=environment']);
  assert.deepEqual(urls('dv1'), ['/customers/DV1']);
  assert.deepEqual(urls('yok-boyle'), []);
});
