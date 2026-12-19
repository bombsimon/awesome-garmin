# Contributing

Contributions are always welcome! This list exists to help people who build
things for Garmin, and people who want to learn how. It's not a mirror of the
Connect IQ store or a place to promote products, so please check that your
resource fits before opening a PR.

## What we're looking for

- **It works today.** There's something to read, install or use right now. No
  waitlists, "coming soon" pages or repositories with only a README.
- **Garmin is the point.** Garmin devices, Garmin Connect or FIT files are a
  core part of the resource, not one of many integrations.
- **It's open source.** This is what most of the list is and what we prefer. See
  [closed source](#closed-source) for the exceptions.
- **It's clear what it does.** It should be easy to see who's behind it, how it
  works and what happens to the user's data.

If you made the resource yourself, that's great, just say so in the PR. Opening
the same PR in lots of lists to promote a product is not what this list is for
and will likely get the PR closed.

## Where it goes

| Section                                                                           | What belongs there                                                                                             | Closed source |
| --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | ------------- |
| `watch_faces`, `data_fields`, `widgets`, `device_apps`, `audio_content_providers` | Connect IQ apps, by app type                                                                                   | No            |
| `barrels`                                                                         | Monkey C libraries to use in other projects                                                                    | No            |
| `companion_apps`                                                                  | Phone or desktop apps that pair with an app on the device or work with the device directly                     | No            |
| `tools`                                                                           | Tools that help you develop Connect IQ apps                                                                    | Yes           |
| `miscellaneous`                                                                   | Other development resources such as documentation, forums, samples and repositories with several types of apps | Yes           |
| `garmin_data`                                                                     | Anything that reads, writes, converts, syncs or analyzes Garmin data or FIT files                              | Yes           |

An app that only sends data to or reads data from Garmin Connect belongs in
`garmin_data`, not `companion_apps`.

## Closed source

Apps that run on the device, barrels and companion apps must link to their
source code. Without the source there's nothing to learn from, and the Connect
IQ store already does a better job of listing apps.

Closed source resources can be added to `tools`, `miscellaneous` and
`garmin_data` if they meet everything above and also:

- Are free, or have a free tier that's useful on its own.
- Are added by someone who discloses if they're affiliated with it.

Set `closed_source = true` on these so they're marked with 🔒 in the README.

```toml
"https://example.com" = { name = "Example", description = "What it does", closed_source = true }
```

If the source is available, always link to the repository and not the website.

## Adding a resource

**Do not edit `README.md`**, it's generated. Add the resource to
[`awesome.toml`][awesome-toml] instead.

For GitHub and GitLab repositories the URL is enough. Name, description, stars
and last activity are fetched automatically and stay in sync if you change them.

```toml
"https://github.com/bombsimon/garmin-seaside" = {}
```

Only set `description` if the repository doesn't have one. For anything that's
not on GitHub or GitLab, set both `name` and `description`.

```toml
"https://example.com" = { name = "Example", description = "What it does" }
```

Each section is sorted by ASCII value, so uppercase letters come before
lowercase letters. CI will fail if the order is wrong. You can check it locally
from the root of the repository:

```sh
bash .github/workflows/check_sorting.sh
```

[awesome-toml]: ./awesome-generator/awesome.toml
