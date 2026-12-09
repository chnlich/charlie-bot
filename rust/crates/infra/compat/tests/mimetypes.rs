//! The built-in content-type table on the paths the static files serve: suffixes in any case, a compound suffix
//! that names the type under an encoding suffix, and the paths that name no type.

use charliebot_compat::mimetypes::MimeTypes;

#[test]
fn guesses_the_type_of_a_path_from_its_suffix() {
  let database = MimeTypes::builtin();
  let cases = [
    ("/static/file.css", Some("text/css")),
    ("/static/file.3gp", Some("audio/3gpp")),
    ("/static/file.a", Some("application/octet-stream")),
    ("/static/x.JS", Some("text/javascript")),
    ("/static/x.SVGZ", Some("image/svg+xml")),
    ("/static/x.TGZ", Some("application/x-tar")),
    ("/static/x.tar.gz", Some("application/x-tar")),
    ("/static/x.gz.gz", Some("application/gzip")),
    ("/static/x.html.br", Some("text/html")),
    ("/static/x.png.bz2", Some("image/png")),
    ("/static/x.UNKNOWNEXT", None),
    ("/static/file.Z", None),
    ("/static/.hidden", None),
    ("/static.d/noext", None),
  ];
  for (path, expected) in cases {
    assert_eq!(database.guess_type(path), expected, "guess_type({path:?})");
  }
}
