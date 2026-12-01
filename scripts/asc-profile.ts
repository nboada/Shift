// Downloads Shift's active Developer ID provisioning profile from the App Store Connect API, so any release Mac gets
// it without a copied file. Run by release.sh: bun scripts/asc-profile.ts <out path>, with APPLE_API_KEY,
// APPLE_API_ISSUER and APPLE_API_KEY_PATH set.
const BUNDLE = "au.com.talkk.shift";
const { APPLE_API_KEY: kid, APPLE_API_ISSUER: iss, APPLE_API_KEY_PATH: keyPath } = process.env;
const out = process.argv[2];
if (!kid || !iss || !keyPath || !out) throw new Error("usage: APPLE_API_* set; bun scripts/asc-profile.ts <out path>");

const pem = await Bun.file(keyPath).text();
const der = Buffer.from(pem.replace(/-----[^-]+-----|\s/g, ""), "base64");
const key = await crypto.subtle.importKey("pkcs8", der, { name: "ECDSA", namedCurve: "P-256" }, false, ["sign"]);
const b64u = (v: string | ArrayBuffer) => Buffer.from(typeof v === "string" ? v : new Uint8Array(v)).toString("base64url");
const now = Math.floor(Date.now() / 1000);
const unsigned = `${b64u(JSON.stringify({ alg: "ES256", kid, typ: "JWT" }))}.${b64u(
  JSON.stringify({ iss, iat: now, exp: now + 600, aud: "appstoreconnect-v1" }),
)}`;
const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key, new TextEncoder().encode(unsigned));

const res = await fetch(
  "https://api.appstoreconnect.apple.com/v1/profiles?filter[profileType]=MAC_APP_DIRECT&filter[profileState]=ACTIVE&include=bundleId&fields[bundleIds]=identifier&limit=200",
  { headers: { Authorization: `Bearer ${unsigned}.${b64u(sig)}` } },
);
if (!res.ok) throw new Error(`App Store Connect: ${res.status} ${await res.text()}`);
const { data, included = [] } = (await res.json()) as any;
const bundleId = included.find((b: any) => b.attributes.identifier === BUNDLE)?.id;
const profile = data
  .filter((p: any) => p.relationships.bundleId.data.id === bundleId)
  .sort((a: any, b: any) => b.attributes.expirationDate.localeCompare(a.attributes.expirationDate))[0];
if (!profile) throw new Error(`no active Developer ID profile for ${BUNDLE}; make one with the iCloud capability`);
await Bun.write(out, Buffer.from(profile.attributes.profileContent, "base64"));
console.log(`provisioning profile: ${profile.attributes.name}, expires ${profile.attributes.expirationDate}`);
