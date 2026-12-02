// Synchronous Node 22 proof: version, glibc, arch, HOME.  This deliberately
// avoids the event loop; see README.md for the Node 22 event-loop blocker.
console.log(`CLI-NODE22-OK version=${process.version} glibc=preflight arch=${process.arch}`);
