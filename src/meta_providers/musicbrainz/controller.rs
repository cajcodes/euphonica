use std::time::SystemTime;

use gtk::prelude::*;
extern crate bson;

use musicbrainz_rs::{
    client::MusicBrainzClient,
    entity::{artist::*, artist_credit::ArtistCredit, recording::Recording, release::*},
    error::Error as MBError,
    prelude::*,
};

use crate::{
    common::song::get_title_from_mpd_song,
    config::APPLICATION_USER_AGENT,
    meta_providers::{
        base::{AlbumKey, ArtistKey},
        models::ImageMeta,
    },
    utils::{meta_provider_settings, settings_manager},
};

use super::{
    super::{MetadataProvider, models, prelude::*},
    PROVIDER_KEY,
};

/// v0.99: updated to musicbrainz_rs v0.12 which has cover art URL handling & retrying built-in.
/// Since we're already handling retries here, we never return MetadataError::Reqwest, which
/// means MetadataChain will never retry this provider.
pub struct MusicBrainzWrapper {
    last_request_time: SystemTime,
    client: MusicBrainzClient,
}

fn pack_error<T>(existing: T, mbe: MBError) -> MetadataError<T> {
    match mbe {
        // Included here, but shouldn't be reachable
        MBError::ReqwestError(e) => MetadataError::Reqwest(existing, e),
        MBError::NotFound(_) => MetadataError::NotFound(existing),
        MBError::MaxRetriesExceeded => MetadataError::RateLimit(existing),
        _ => MetadataError::Parse(existing),
    }
}

impl MetadataProvider for MusicBrainzWrapper {
    fn new() -> Self {
        let settings = settings_manager().child("metaprovider");
        let mut client = MusicBrainzClient::default();
        client.max_retries = settings.uint("n-tries").max(1);
        let _ = client.set_user_agent(APPLICATION_USER_AGENT);
        Self {
            last_request_time: SystemTime::now(),
            client,
        }
    }

    /// Schedule getting album metadata from MusicBrainz.
    /// A signal will be emitted to notify the caller when the result arrives.
    fn get_album_meta(
        &mut self,
        key: &mut AlbumKey,
        existing: Option<models::AlbumMeta>,
    ) -> MetadataResult<Option<models::AlbumMeta>> {
        sleep_between_requests(self.last_request_time);
        if !meta_provider_settings(PROVIDER_KEY).boolean("enabled") {
            return Ok(existing);
        }

        let mut new_result: models::AlbumMeta;

        if let Some(mbid) = key.mbid.as_ref() {
            println!("[MusicBrainz] Fetching release by MBID: {}", &mbid);
            self.last_request_time = SystemTime::now();
            match Release::fetch()
                .id(mbid)
                .with_artist_credits()
                .execute_with_client(&self.client)
            {
                Ok(release) => {
                    new_result = release.into();
                }
                Err(e) => {
                    eprintln!("[MusicBrainz] Could not fetch album metadata: {:?}", &e);
                    return Err(pack_error(existing, e));
                }
            }
        }
        // Else there must be an artist tag before we can search reliably
        else if let (title, Some(artist)) = (&key.title, &key.albumartist) {
            // Ensure linkages match those on MusicBrainz.
            // TODO: use multiple ORed artist clauses instead.
            println!("[MusicBrainz] Searching release with title = {title} and artist = {artist}");
            self.last_request_time = SystemTime::now();
            match Release::search(search_param(&[
                lucene_phrase("release", title),
                lucene_phrase("artist", artist),
            ]))
            .with_artist_credits()
            .execute_with_client(&self.client)
            {
                Ok(found) => {
                    if let Some(first) = found.entities.into_iter().nth(0) {
                        new_result = first.into();
                    } else {
                        eprintln!("[MusicBrainz] No release found for artist & album title");
                        return Err(MetadataError::NotFound(existing));
                    }
                }
                Err(e) => {
                    eprintln!("[MusicBrainz] Could not fetch album metadata: {:?}", &e);
                    return Err(pack_error(existing, e));
                }
            }
        } else {
            eprintln!("[MusicBrainz] Either MBID or BOTH album name & artist must be provided");
            return Err(MetadataError::InsufficientKey(existing));
        }

        if let Some(old) = existing {
            new_result = old.merge(new_result);
        }

        if meta_provider_settings(PROVIDER_KEY).boolean("download-album-art") {
            // Newer musicbrainz_rs versions are also aware of the cover art link situation,
            // but we'd just like to get a direct link for our existing fetch machinery.
            new_result.image.push(ImageMeta {
                // in reality, we don't really know the quality. However, its likely a highres version.
                size: models::ImageSize::Mega,
                url: format!(
                    "{}/release/{}/front",
                    &self.client.coverart_archive_url,
                    new_result.mbid.clone().unwrap()
                ),
            });
        }
        Ok(Some(new_result))
    }

    /// Schedule getting artist metadata from MusicBrainz.
    /// A signal will be emitted to notify the caller when the result arrives.
    /// Since images have varying aspect ratios, we will use a simple entropy-based cropping
    /// algorithm.
    fn get_artist_meta(
        &mut self,
        key: &mut ArtistKey,
        existing: std::option::Option<models::ArtistMeta>,
    ) -> MetadataResult<Option<models::ArtistMeta>> {
        sleep_between_requests(self.last_request_time);
        if meta_provider_settings(PROVIDER_KEY).boolean("enabled") {
            if let Some(mbid) = key.mbid.as_ref() {
                println!("[MusicBrainz] Fetching artist by MBID: {mbid}");
                self.last_request_time = SystemTime::now();
                match Artist::fetch()
                    .id(mbid)
                    .with_url_relations()
                    .execute_with_client(&self.client)
                {
                    Ok(artist) => {
                        let new: models::ArtistMeta = artist.into();
                        // If there is existing data, merge new data to it
                        Ok(Some(if let Some(old) = existing {
                            old.merge(new)
                        } else {
                            new
                        }))
                    }
                    Err(e) => {
                        eprintln!("[MusicBrainz] Could not fetch artist metadata: {:?}", &e);
                        Err(pack_error(existing, e))
                    }
                }
            }
            // If MBID is not available we'll look up by artist name plus an example song for disambiguation.
            else {
                let example_song = key.example_song.clone();
                println!(
                    "[MusicBrainz] Fetching artist with name = {} and example song {}",
                    &key.name, &example_song.file
                );
                let mut clauses = vec![
                    lucene_phrase("recording", &get_title_from_mpd_song(example_song.as_ref())),
                    lucene_phrase("artistname", &key.name),
                ];
                if let Some(album_mbid) = example_song.album_mbid.as_deref() {
                    clauses.push(lucene_phrase("reid", album_mbid));
                } else if let Some(album) = example_song.album.as_deref() {
                    clauses.push(lucene_phrase("release", album));
                }

                self.last_request_time = SystemTime::now();
                let mb_artist;
                match Recording::search(search_param(&clauses))
                    .with_url_relations()
                    .execute_with_client(&self.client)
                {
                    Ok(found_recordings) => {
                        if let Some(recording) = found_recordings.entities.into_iter().next() {
                            // First, try looking in the credited artists of this example song
                            mb_artist = recording
                                .artist_credit
                                .and_then(|credits| find_credited_artist(credits, &key.name))
                                .or_else(|| {
                                    eprintln!("[MusicBrainz] artist not found in example song's credits; looking in first found release.");
                                    // Failing that, look in the first Release's credited artists
                                    recording
                                        .releases
                                        .and_then(|vec| vec.into_iter().next())
                                        .and_then(|release| release.artist_credit)
                                        .and_then(|credits| find_credited_artist(credits, &key.name))
                                });
                        } else {
                            mb_artist = None;
                        }
                    }
                    Err(e) => {
                        println!("[MusicBrainz] Could not fetch artist metadata: {:?}", &e);
                        return Err(pack_error(existing, e));
                    }
                };

                if let Some(new) = mb_artist.map(models::ArtistMeta::from) {
                    Ok(Some(if let Some(old) = existing {
                        old.merge(new)
                    } else {
                        new
                    }))
                } else {
                    eprintln!("[MusicBrainz] No artist metadata found for {}", key.name);
                    Err(MetadataError::NotFound(existing))
                }
            }
        } else {
            Ok(existing)
        }
    }

    /// MusicBrainz does not provide lyrics.
    fn get_lyrics(&mut self, _key: &mpd::Song) -> MetadataResult<Option<models::Lyrics>> {
        Ok(None)
    }
}

/// A Lucene phrase clause for a MusicBrainz search, with quotes and backslashes in the
/// value escaped.
fn lucene_phrase(field: &str, value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{field}:\"{escaped}\"")
}

/// The `query` parameter for a MusicBrainz search, with every clause required.
/// musicbrainz_rs appends it to the request URL as-is, so it is percent-encoded here:
/// otherwise an `&` in a name would end the parameter.
fn search_param(clauses: &[String]) -> String {
    format!("query={}", urlencoding::encode(&clauses.join(" AND ")))
}

/// The credited artist named `name`, ignoring case. Falls back to the first credit whose
/// name contains it, so a credit like "Kai Rivers" can't win over an exact "Kai".
fn find_credited_artist(credits: Vec<ArtistCredit>, name: &str) -> Option<Artist> {
    let name = name.to_lowercase();
    let exact = credits.iter().position(|credit| {
        credit.name.to_lowercase() == name || credit.artist.name.to_lowercase() == name
    });
    let index = exact.or_else(|| {
        credits
            .iter()
            .position(|credit| credit.artist.name.to_lowercase().contains(&name))
    })?;
    credits.into_iter().nth(index).map(|credit| credit.artist)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decoded `query` parameter of the URL musicbrainz_rs would request.
    fn sent_query(param: String) -> String {
        let url = Recording::search(param)
            .as_api_request(&MusicBrainzClient::default())
            .url;
        let params: Vec<&str> = url.split_once('?').unwrap().1.split('&').collect();
        let queries: Vec<&str> = params
            .iter()
            .filter_map(|p| p.strip_prefix("query="))
            .collect();
        assert_eq!(queries.len(), 1, "{url}");
        for p in &params {
            assert!(p.contains('='), "stray parameter {p:?} in {url}");
        }
        urlencoding::decode(queries[0]).unwrap().into_owned()
    }

    #[test]
    fn test_search_sends_every_clause() {
        let clauses = [
            lucene_phrase("recording", "Naked as We Came"),
            lucene_phrase("artistname", "Iron & Wine"),
            lucene_phrase("release", "Our Endless Numbered Days"),
        ];
        assert_eq!(
            sent_query(search_param(&clauses)),
            r#"recording:"Naked as We Came" AND artistname:"Iron & Wine" AND release:"Our Endless Numbered Days""#
        );
    }

    #[test]
    fn test_search_escapes_quotes_and_url_characters() {
        let clauses = [
            lucene_phrase("recording", r#"Say "Hi" #1 + 50% \ more?"#),
            lucene_phrase("artistname", "AC/DC"),
        ];
        assert_eq!(
            sent_query(search_param(&clauses)),
            r#"recording:"Say \"Hi\" #1 + 50% \\ more?" AND artistname:"AC/DC""#
        );
    }

    fn credits(names: &[(&str, &str)]) -> Vec<ArtistCredit> {
        serde_json::from_value(serde_json::Value::Array(
            names
                .iter()
                .map(|(credited, id)| {
                    serde_json::json!({
                        "name": credited,
                        "joinphrase": "",
                        "artist": {"id": id, "name": credited, "sort-name": credited},
                    })
                })
                .collect(),
        ))
        .unwrap()
    }

    #[test]
    fn test_find_credited_artist_prefers_an_exact_name() {
        let found = |name| {
            find_credited_artist(credits(&[("Kai Rivers", "a"), ("Kai", "b")]), name)
                .map(|artist| artist.id)
        };
        assert_eq!(found("kai").as_deref(), Some("b"));
        assert_eq!(found("Kai Rivers").as_deref(), Some("a"));
        // No exact credit: keep the old substring fallback.
        assert_eq!(found("Rivers").as_deref(), Some("a"));
        assert_eq!(found("Low Tide"), None);
    }
}
