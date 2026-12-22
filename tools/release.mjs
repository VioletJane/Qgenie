import {createHash, createPrivateKey, createPublicKey, sign, verify} from 'node:crypto';
import {readFileSync, writeFileSync, statSync} from 'node:fs';
import assert from 'node:assert/strict';

const {QGENIE_UPDATE_REPO:repository, QGENIE_UPDATE_PUBLIC_KEY:pub, GITHUB_REF_NAME:tag}=process.env;
const version=readFileSync('src-tauri/Cargo.toml','utf8').match(/^version\s*=\s*"([^"]+)"/m)?.[1];
assert(version && !('version' in JSON.parse(readFileSync('src-tauri/tauri.conf.json'))),'Use the Cargo package version');
assert.equal(tag,'v'+version);
assert.match(version,/^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$/);
assert.match(repository||'',/^[\w.-]+\/[\w.-]+$/);
assert.equal(repository,process.env.GITHUB_REPOSITORY,'Set QGENIE_UPDATE_REPO explicitly to the publishing repository');
assert.equal(Buffer.from(pub||'','base64').length,32);
if (!process.argv.includes('--check')) {
  const key=createPrivateKey({key:Buffer.from(process.env.QGENIE_UPDATE_PRIVATE_KEY,'base64'),format:'der',type:'pkcs8'});
  const pk=createPublicKey(key);
  assert.equal(pk.asymmetricKeyType,'ed25519');
  assert.equal(Buffer.from(pk.export({format:'jwk'}).x,'base64url').toString('base64'),pub);
  function hash(name,limit=128<<20) {
    const path='dist/'+name,size=statSync(path).size;
    assert(size>0 && size<=limit,name);
    return createHash('sha256').update(readFileSync(path)).digest('hex');
  }
  const release={repository,version,windows:hash('Qgenie.exe'),linux:hash('qgenie-server'),
    zip:hash('Qgenie-windows-x64.zip',256<<20),tar:hash('Qgenie-linux-x64.tar.gz',256<<20)};
  const data=Buffer.from(['qgenie-release-v1',...Object.values(release)].join('\n'));
  release.signature=sign(null,data,key).toString('base64');
  assert(verify(null,data,pk,Buffer.from(release.signature,'base64')));
  // Keep the v1 updater manifest byte-compatible with existing clients.
  const setup={repository,version,setup:hash('Qgenie-setup-x64.exe',256<<20)};
  const message=Buffer.from(['qgenie-setup-v1',repository,version,setup.setup].join('\n'));
  setup.signature=sign(null,message,key).toString('base64');
  assert(verify(null,message,pk,Buffer.from(setup.signature,'base64')));
  writeFileSync('dist/setup.json',JSON.stringify(setup,null,2),{flag:'wx'});
  writeFileSync('dist/latest.json',JSON.stringify(release,null,2),{flag:'wx'});
}
