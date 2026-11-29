// The site Picacho runs in. A site embedding Picacho replaces this file with
// its own; anything left out keeps the default (see web/README.md).
window.picachoHost = {
	// The product's name in the loading screen's messages.
	name: 'Picacho',
	// A path on this site that fetches other sites for Picacho (it can't
	// read their answers itself): `GET|POST <relay>?url=<address>`. Without
	// one, only this site and sites that allow it (CORS) can be reached.
	relay: null,
	// The mailbox this site serves, added at start: { email, name }. Its
	// JMAP session is at this site's /.well-known/jmap.
	account: null,
	// Where error messages link for help: an article per kind of failure.
	help: {
		browser: 'https://github.com/pinaltech/Picacho/blob/dev/web/README.md',
		start: 'https://github.com/pinaltech/Picacho/issues'
	},
	// Where to go to sign out of the site.
	signOut: null
};
