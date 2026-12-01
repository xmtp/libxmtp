import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { copyFile, mkdir, mkdtemp, readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as pause } from "node:timers/promises";
import { Agent, createSigner, createUser } from "@xmtp/agent-sdk";
import { Client, prepareMigrationArchive } from "@xmtp/node-sdk";

const [fixtureDir, url] = process.argv.slice(2);
assert.equal(new URL(url).hostname, "127.0.0.1");
const root = await mkdtemp(join(tmpdir(), "xmtp-sdk-800-"));
async function options(name) {
  const directory = join(root, name);
  await mkdir(directory);
  return {
    backend: { url }, deviceSync: false,
    storage: { location: { directory }, encryptionKey: randomBytes(32) },
  };
}
async function receive(client, conversationId, messageId, text) {
  for (let attempt = 0; attempt < 45; attempt++) {
    await client.conversations.sync();
    const conversation = await client.conversations.getById(conversationId);
    if (conversation) {
      await conversation.sync();
      const message = await client.conversations.getMessageById(messageId);
      if (message) {
        assert.deepEqual(message.content, { kind: "text", value: text });
        return { conversation, message };
      }
    }
    await pause(500);
  }
  throw new Error("Timed out receiving " + text);
}
const fixture = JSON.parse(await readFile(join(fixtureDir, "expected-records.json"), "utf8"));
const alice = createUser("0x" + "37".repeat(32)); // Public synthetic fixture identity.
const bob = createUser();
const aOptions = await options("node");
const bOptions = await options("agent");
let node, agent, stream;
try {
  node = await Client.create(createSigner(alice), aOptions);
  agent = await Agent.create(createSigner(bob), bOptions);
  assert.notEqual(node.inboxId, agent.client.inboxId);
  const identities = [node.installationId, agent.client.installationId];
  const dm = await agent.createDmWithAddress(alice.account.address);
  const first = await dm.sendText("agent to node");
  const received = await receive(node, dm.id, first, "agent to node");
  const reply = await received.conversation.sendText("node to agent");
  await receive(agent.client, dm.id, reply, "node to agent");
  const group = await node.conversations.createGroup([agent.client.inboxId]);
  const groupMessage = await group.sendText("group to agent");
  const groupCopy = await receive(agent.client, group.id, groupMessage, "group to agent");
  const savedCursor = groupCopy.message.deliveryCursor;
  assert.ok(savedCursor);
  const groupId = group.id;
  const dmId = dm.id;
  await Promise.all([node.end(), agent.client.end()]);
  node = await Client.create(createSigner(alice), aOptions);
  agent = await Agent.create(createSigner(bob), bOptions);
  assert.deepEqual([node.installationId, agent.client.installationId], identities);
  assert.ok(await node.conversations.getMessageById(first));
  assert.ok(await agent.client.conversations.getMessageById(reply));
  assert.ok(await node.conversations.getById(dmId));
  const sourceGroup = await node.conversations.getById(groupId);
  const destinationGroup = await agent.client.conversations.getById(groupId);
  const replayId = await sourceGroup.sendText("after saved cursor");
  stream = destinationGroup.streamMessages({ from: savedCursor });
  await stream.ready();
  const seen = [];
  const reader = stream.onValue(message => { seen.push(message.id); });
  for (let i = 0; i < 60 && !seen.includes(replayId); i++) await pause(500);
  await stream.end();
  await reader;
  assert.ok(seen.includes(replayId));
  assert.ok(!seen.includes(groupMessage));
  console.log("Node and Agent exchanged a DM and reply, delivered a group message, reopened both encrypted installations, and resumed from the saved group cursor.");

  const file = "react-native-5.7.0.db3";
  const databasePath = join(root, file);
  for (const suffix of ["", ".sqlcipher_salt"]) {
    await copyFile(join(fixtureDir, file + suffix), databasePath + suffix);
  }
  const archiveKey = randomBytes(32);
  const report = await prepareMigrationArchive({
    databasePath, databaseKey: Buffer.from(fixture.databaseKeyHex, "hex"),
    archiveKey, outputPath: join(root, "history.xmtp"),
  });
  assert.deepEqual([report.groupCount, report.messageCount, report.consentCount],
    [BigInt(fixture.counts.groups), BigInt(fixture.counts.messages), BigInt(fixture.counts.consent)]);
  await node.archives.importFromFile(report.archivePath, archiveKey);
  const imported = await node.conversations.getById(fixture.groups[0].id);
  assert.ok(imported);
  assert.equal((await imported.state()).common.isActive, false);
  for (const record of fixture.messages) {
    const actual = await node.conversations.getMessageById(record.id);
    assert.equal(actual?.content.value, record.text);
  }
  for (const record of fixture.consent) {
    const entity = record.entityType === "conversation_id"
      ? { kind: "conversation", conversationId: record.entity }
      : { kind: "inbox", inboxId: record.entity };
    assert.equal(await node.preferences.consentState(entity), record.state);
  }
  console.log("Imported the React Native 5.7.0 fixture. One inactive group, two messages, and two consent records matched the independently recorded values.");
} finally {
  await stream?.end();
  await Promise.allSettled([node?.end(), agent?.client.end()]);
}
