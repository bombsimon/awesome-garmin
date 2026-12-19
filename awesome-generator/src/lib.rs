use futures::StreamExt;
use gitlab::{api::AsyncQuery, AsyncGitlab};
use handlebars::{no_escape, Context, Handlebars, Helper, HelperResult, Output, RenderContext};
use octocrab::{models::Author, Octocrab};
use serde::{Deserialize, Serialize};
use serde_with::{serde_as, NoneAsEmptyString};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    sync::{Arc, Mutex},
};

pub mod search;

/// The template that will be used to render the README.
const TEMPLATE: &str = include_str!("readme.md.hbs");

/// We do concurrent requests to GitHub and GitLab to speed up the process but we don't want to
/// hammer too hard so we limit the concurrent requests.
const MAX_CONCURRENT_REQUESTS: usize = 20;

/// If a repository has been inactive for more than 2 years we consider it to be inactive. These
/// might still be useful for reference but are put away under a separate menu to reduce noise.
const MAX_AGE_BEFORE_OLD: std::time::Duration = std::time::Duration::from_secs(86400 * 365 * 2);

/// Represents an owner fix that needs to be applied to the toml file.
#[derive(Debug, Serialize)]
struct OwnerFix {
    old_url: String,
    new_url: String,
}

/// Collects all issues found during README generation that can be auto-fixed.
#[derive(Debug, Default, Serialize)]
struct TomlFixes {
    /// URLs where the owner in the toml doesn't match the actual repo owner
    owner_mismatches: Vec<OwnerFix>,
    /// URLs that returned "Not Found" and should be removed
    not_found: Vec<String>,
}

/// [`GarminResources`] is a nested [`BTreeMap`] that contains each resource type and for each type
/// one active and one inactive key with a list of resources. The content looks something like
/// this:
///
/// ```json
/// {
///   "watch_face": {
///     "active": [ resource_1, resource_2, resource_3 ],
///     "inactive": [ resource_4 ]
///   },
///   "device_app": {
///     "active": [ resource_5, resource_6 ],
///     "inactive": []
///   }
/// }
/// ```
type GarminResources = BTreeMap<String, BTreeMap<String, Vec<GarminResource>>>;

/// A resource type is the type a resource can have mapped to the Garmin ecosystem. This also
/// includes some extra types for those projects not related to device app development.
/// https://developer.garmin.com/connect-iq/connect-iq-basics/app-types/
#[derive(Clone, Debug)]
enum ResourceType {
    WatchFace,
    DataField,
    Widget,
    DeviceApp,
    AudioContentProvider,
    Barrel,
    Tool,
    CompanionApp,
    GarminData,
    Miscellaneous,
}

impl TryFrom<String> for ResourceType {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "1" => Ok(Self::WatchFace),
            "2" => Ok(Self::DeviceApp),
            "3" => Ok(Self::Widget),
            "4" => Ok(Self::DataField),
            "5" => Ok(Self::AudioContentProvider),
            id => Err(anyhow::anyhow!("invalid type id: {}", id)),
        }
    }
}

impl ResourceType {
    /// The status key will be based on the cut-off date for some resource types but not all. For
    /// the specified resource types we never put them in the `inactive` key since we always want
    /// to display them.
    fn status_key(&self, is_old: bool) -> String {
        let inactive = match self {
            ResourceType::AudioContentProvider
            | ResourceType::Barrel
            | ResourceType::Tool
            | ResourceType::CompanionApp
            | ResourceType::GarminData
            | ResourceType::Miscellaneous => false,
            _ => is_old,
        };

        String::from(if inactive { "inactive" } else { "active" })
    }
}

impl std::fmt::Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WatchFace => write!(f, "watch_face"),
            Self::DataField => write!(f, "data_field"),
            Self::Widget => write!(f, "widget"),
            Self::DeviceApp => write!(f, "device_app"),
            Self::AudioContentProvider => write!(f, "audio_content_provider"),
            Self::Barrel => write!(f, "barrel"),
            Self::Tool => write!(f, "tool"),
            Self::CompanionApp => write!(f, "companion_app"),
            Self::Miscellaneous => write!(f, "miscellaneous"),
            Self::GarminData => write!(f, "garmin_data"),
        }
    }
}

/// The TomlFileItem represents a single row in the TOML file that is used to define resources.
/// Currently it only contains support for a custom name, a description and if the resource is closed
/// source. This is mostly useful if the resource is not a GitHub or GitLab repository.
#[serde_as]
#[derive(Debug, Serialize, Deserialize)]
struct TomlFileItem {
    #[serde_as(as = "NoneAsEmptyString")]
    #[serde(default)]
    name: Option<String>,
    #[serde_as(as = "NoneAsEmptyString")]
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    closed_source: bool,
}

/// The TOML file holds all resources that should be generated in the final README.
#[derive(Debug, Deserialize)]
struct TomlFile {
    watch_faces: HashMap<String, TomlFileItem>,
    data_fields: HashMap<String, TomlFileItem>,
    widgets: HashMap<String, TomlFileItem>,
    device_apps: HashMap<String, TomlFileItem>,
    audio_content_providers: HashMap<String, TomlFileItem>,
    barrels: HashMap<String, TomlFileItem>,
    tools: HashMap<String, TomlFileItem>,
    companion_apps: HashMap<String, TomlFileItem>,
    garmin_data: HashMap<String, TomlFileItem>,
    miscellaneous: HashMap<String, TomlFileItem>,
}

/// A [`GarminResource`] is the resource that is populated after resolving the TOML file contents
/// and fetching additional information from an API. It holds all the data used to render the
/// README items.
#[derive(Debug, Serialize, Deserialize)]
struct GarminResource {
    name: String,
    description: Option<String>,
    url: String,
    #[serde(with = "ymd_date")]
    last_updated: Option<chrono::DateTime<chrono::Utc>>,
    is_archived: bool,
    #[serde(default)]
    is_closed_source: bool,
    star_count: Option<u32>,
}

/// The data that is passed to render the template. It contains all the resolved Garmin resources
/// grouped by type and a timestamp to set when the file was generated.
#[derive(Serialize, Deserialize)]
struct Template {
    resources: GarminResources,
    updated_at: String,
}

/// The GitLab client does not come with pre-defined types, instead it will deserialize to whatever
/// type the user define. This is the only data we're currently interested in.
#[derive(Debug, Deserialize)]
struct GitLabProject {
    name: String,
    description: Option<String>,
    last_activity_at: chrono::DateTime<chrono::Utc>,
    archived: bool,
    star_count: u32,
}

/// Generate the README based on all the contents in `awesome.toml`. If the element is a link to
/// GitHub or GitLab their API will be called to fetch description and information about last
/// activity.
///
/// If `sample` is set, only up to that many resources per section are included. See
/// [`sample_resources`] for how they are picked.
pub async fn generate_readme(sample: Option<usize>) -> anyhow::Result<()> {
    let resources = read_toml_file()?;
    let octocrab = Arc::new(github_client()?);
    let glab = Arc::new(gitlab_client().await?);

    let data: Arc<Mutex<GarminResources>> = Arc::new(Mutex::new(BTreeMap::new()));
    let fixes: Arc<Mutex<TomlFixes>> = Arc::new(Mutex::new(TomlFixes::default()));

    let resource_types = vec![
        (ResourceType::WatchFace, resources.watch_faces),
        (ResourceType::DataField, resources.data_fields),
        (ResourceType::Widget, resources.widgets),
        (ResourceType::DeviceApp, resources.device_apps),
        (
            ResourceType::AudioContentProvider,
            resources.audio_content_providers,
        ),
        (ResourceType::Barrel, resources.barrels),
        (ResourceType::Tool, resources.tools),
        (ResourceType::CompanionApp, resources.companion_apps),
        (ResourceType::GarminData, resources.garmin_data),
        (ResourceType::Miscellaneous, resources.miscellaneous),
    ];

    let mut futures = Vec::new();
    for (resource_type, resources) in resource_types {
        let resources = match sample {
            Some(limit) => sample_resources(resources, limit),
            None => resources.into_iter().collect(),
        };

        for (resource_url, resource) in resources {
            futures.push(update_resource(
                resource_type.clone(),
                resource_url,
                resource,
                octocrab.clone(),
                glab.clone(),
                data.clone(),
                fixes.clone(),
            ));
        }
    }

    let stream = futures::stream::iter(futures).buffer_unordered(MAX_CONCURRENT_REQUESTS);
    stream.collect::<Vec<_>>().await;

    let mut hb = Handlebars::new();
    hb.register_escape_fn(no_escape);
    hb.register_template_string("readme", TEMPLATE).unwrap();
    hb.register_helper("resourceList", Box::new(resource_list_helper));
    hb.register_helper("resourceCount", Box::new(resource_count_helper));

    {
        let mut d = data.lock().unwrap();
        for (_, v) in d.iter_mut() {
            for (_, i) in v.iter_mut() {
                sorted_resources(i);
            }
        }
    }

    let template = Template {
        resources: Arc::try_unwrap(data).unwrap().into_inner()?,
        updated_at: chrono::Utc::now().format("%Y-%m-%d").to_string(),
    };

    print!("{}", hb.render("readme", &template)?);

    // Write fixes file if there are any issues to fix
    let fixes = Arc::try_unwrap(fixes).unwrap().into_inner()?;
    if !fixes.owner_mismatches.is_empty() || !fixes.not_found.is_empty() {
        let fixes_json = serde_json::to_string_pretty(&fixes)?;
        std::fs::write("toml-fixes.json", fixes_json)?;
        eprintln!(
            "\n📝 Found {} owner mismatch(es) and {} not-found resource(s). Written to toml-fixes.json",
            fixes.owner_mismatches.len(),
            fixes.not_found.len()
        );
    }

    Ok(())
}

/// Build a GitHub client authenticated with the personal access token in `GITHUB_TOKEN`.
fn github_client() -> anyhow::Result<Octocrab> {
    let token = std::env::var("GITHUB_TOKEN")
        .map_err(|err| anyhow::anyhow!("could not read `GITHUB_TOKEN`: {err:?}"))?;

    Ok(octocrab::OctocrabBuilder::new()
        .personal_token(token)
        .build()?)
}

/// Build a GitLab client from `GITLAB_TOKEN` (personal access token) or `GITLAB_OAUTH_TOKEN`. The
/// latter is what `glab` stores after a browser login and must be sent as a bearer token.
async fn gitlab_client() -> anyhow::Result<AsyncGitlab> {
    if let Ok(token) = std::env::var("GITLAB_TOKEN") {
        return Ok(gitlab::GitlabBuilder::new("gitlab.com", token)
            .build_async()
            .await?);
    }

    let token = std::env::var("GITLAB_OAUTH_TOKEN").map_err(|_| {
        anyhow::anyhow!("either `GITLAB_TOKEN` or `GITLAB_OAUTH_TOKEN` must be set")
    })?;

    Ok(gitlab::GitlabBuilder::new("gitlab.com", token)
        .oauth2_token()
        .build_async()
        .await?)
}

fn resource_count_helper(
    h: &Helper,
    _: &Handlebars,
    _: &Context,
    _: &mut RenderContext,
    out: &mut dyn Output,
) -> HelperResult {
    let mut count = 0;

    if let Some(active) = h.param(0) {
        if let Some(arr) = active.value().as_array() {
            count += arr.len();
        }
    }

    if let Some(inactive) = h.param(1) {
        if let Some(arr) = inactive.value().as_array() {
            count += arr.len();
        }
    }

    out.write(&count.to_string())?;

    Ok(())
}

fn resource_list_helper(
    h: &Helper,
    _: &Handlebars,
    _: &Context,
    _: &mut RenderContext,
    out: &mut dyn Output,
) -> HelperResult {
    let mut output = String::new();

    let show_description = h
        .param(2)
        .is_none_or(|p| p.value().as_bool().unwrap_or(true));

    let active = h.param(0).unwrap().value();
    output.push_str(&resources_to_str(active, show_description));

    if let Some(inactive_list) = h.param(1) {
        let inactive = resources_to_str(inactive_list.value(), show_description);
        if !inactive.is_empty() {
            output.push_str(&format!(
                r#"

### Older resources

<details>
  <summary>Click to expand</summary>

{inactive}

</details>"#
            ));
        }
    }

    out.write(output.as_str())?;

    Ok(())
}

fn resources_to_str(resources: &serde_json::Value, show_description: bool) -> String {
    let mut output = String::new();

    if let Some(active_list) = resources.as_array() {
        if show_description {
            output.push_str("| Name | Description | Last&nbsp;updated | Stars |\n");
            output.push_str("| ---- | ----------- | ----------------- | ----- |\n");
        } else {
            output.push_str("| Name | Last&nbsp;updated | Stars |\n");
            output.push_str("| ---- | ----------------- | ----- |\n");
        }

        for resource in active_list {
            if let Some(name) = resource.get("name").and_then(|n| n.as_str()) {
                let url = resource.get("url").and_then(|u| u.as_str()).unwrap_or("#");
                let description = resource
                    .get("description")
                    .and_then(|d| d.as_str())
                    .map(table_cell_text)
                    .unwrap_or_default();
                let star_count = resource.get("star_count").and_then(|s| s.as_u64());
                let last_updated = resource.get("last_updated").and_then(|l| l.as_str());
                let is_archived = resource.get("is_archived").and_then(|a| a.as_bool());

                let is_closed_source = resource
                    .get("is_closed_source")
                    .and_then(|c| c.as_bool())
                    .unwrap_or_default();
                let closed_source_marker = if is_closed_source { "&nbsp;🔒" } else { "" };

                let archived_marker = if is_archived == Some(true) {
                    "🗄️"
                } else {
                    ""
                };

                let last_updated = match last_updated {
                    Some(date) if !date.is_empty() => format!("{date}&nbsp;{archived_marker}"),
                    _ => archived_marker.to_string(),
                };

                let stars = match star_count {
                    Some(stars) if stars > 0 => format!("⭐{stars}"),
                    _ => String::new(),
                };

                let mut cells = vec![format!("[{name}]({url}){closed_source_marker}")];
                if show_description {
                    cells.push(description);
                }

                cells.push(last_updated);
                cells.push(stars);

                output.push_str(&table_row(&cells));
            }
        }
    }

    output.trim_end().to_string()
}

/// Descriptions are written by others and can contain anything, so pipes are replaced to not end
/// the cell and all whitespace, including newlines, is collapsed to keep the row on a single line.
fn table_cell_text(text: &str) -> String {
    text.replace('|', "-")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every cell is always rendered, even if it's empty, so all rows get the same number of columns.
fn table_row(cells: &[String]) -> String {
    let mut row = String::new();
    for cell in cells {
        row.push_str("| ");
        if !cell.is_empty() {
            row.push_str(cell);
            row.push(' ');
        }
    }

    row.push_str("|\n");
    row
}

/// Read the toml file and return the prased file as a [`TomlFile`].
fn read_toml_file() -> anyhow::Result<TomlFile> {
    let mut toml_content = String::new();
    std::fs::File::open("awesome.toml")
        .expect("Failed to open awesome.toml")
        .read_to_string(&mut toml_content)
        .expect("Failed to read awesome.toml");

    Ok(toml::from_str(&toml_content)?)
}

/// Pick up to `limit` resources by taking one from each host in turn, so a small sample still
/// covers GitHub, GitLab and other sources. Hosts with the most resources go first and URLs are
/// picked in sorted order to keep the result deterministic between runs.
fn sample_resources(
    resources: HashMap<String, TomlFileItem>,
    limit: usize,
) -> Vec<(String, TomlFileItem)> {
    let mut resources_by_host: BTreeMap<String, Vec<(String, TomlFileItem)>> = BTreeMap::new();
    for (resource_url, resource) in resources {
        let host = url::Url::parse(&resource_url)
            .ok()
            .and_then(|parsed_url| parsed_url.host_str().map(str::to_string))
            .unwrap_or_default();

        resources_by_host
            .entry(host)
            .or_default()
            .push((resource_url, resource));
    }

    let mut host_queues = resources_by_host
        .into_values()
        .map(|mut host_resources| {
            host_resources.sort_by(|a, b| a.0.cmp(&b.0));
            host_resources.into_iter()
        })
        .collect::<Vec<_>>();

    // Stable sort keeps alphabetical host order for hosts with the same number of resources.
    host_queues.sort_by_key(|queue| std::cmp::Reverse(queue.len()));

    let mut sampled = Vec::with_capacity(limit);
    while sampled.len() < limit {
        let mut picked_any = false;
        for queue in host_queues.iter_mut() {
            if sampled.len() >= limit {
                break;
            }

            if let Some(resource) = queue.next() {
                sampled.push(resource);
                picked_any = true;
            }
        }

        if !picked_any {
            break;
        }
    }

    sampled
}

/// The resources will be sorted by date - if they have any, and then by name.
fn sorted_resources(resources: &mut [GarminResource]) {
    resources.sort_by(|a, b| match (a.last_updated, b.last_updated) {
        (None, None) => a.name.cmp(&b.name),
        (Some(u1), Some(u2)) => u2.cmp(&u1).then(a.name.cmp(&b.name)),
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
    });
}

/// A single resources is updated based on the URL. It will be added to the `GarminResources` once
/// resolved and not return any data.
async fn update_resource(
    resource_type: ResourceType,
    resource_url: String,
    resource: TomlFileItem,
    octocrab: Arc<Octocrab>,
    glab: Arc<AsyncGitlab>,
    data: Arc<Mutex<GarminResources>>,
    fixes: Arc<Mutex<TomlFixes>>,
) {
    eprintln!("Updating {}", resource_url);

    let (resource, is_old) = if resource_url.contains("github.com") {
        update_github_resource(resource_url, &resource, octocrab, fixes).await
    } else if resource_url.contains("gitlab.com") {
        update_gitlab_resource(resource_url, &resource, glab).await
    } else if let Some(name) = resource.name {
        (
            Some(GarminResource {
                name,
                description: resource.description,
                url: resource_url,
                last_updated: None,
                is_archived: false,
                is_closed_source: resource.closed_source,
                star_count: None,
            }),
            true,
        )
    } else {
        return;
    };

    if let Some(resource) = resource {
        let resource_type_name = resource_type.to_string();
        let resource_status_key = resource_type.status_key(is_old);

        let mut resource_type = data.lock().unwrap();
        let resources = resource_type.entry(resource_type_name).or_default();
        let resource_list = resources.entry(resource_status_key).or_default();

        resource_list.push(resource)
    }
}

/// Will poll the GitHub API and fetch information about the repo.
async fn update_github_resource(
    resource_url: String,
    resource: &TomlFileItem,
    octocrab: Arc<octocrab::Octocrab>,
    fixes: Arc<Mutex<TomlFixes>>,
) -> (Option<GarminResource>, bool) {
    let u = url::Url::parse(&resource_url).unwrap();
    let mut owner_repo = u.path().strip_prefix('/').unwrap().split('/');
    let owner = owner_repo.next().unwrap();
    let repo = owner_repo.next().unwrap();
    let result = match octocrab.repos(owner, repo).get().await {
        Ok(result) => result,
        Err(octocrab::Error::GitHub { source, .. }) => {
            eprintln!("⚠️ Could not get {resource_url}: {}", source.message);

            if source.message.contains("Not Found") {
                fixes.lock().unwrap().not_found.push(resource_url);
            }

            return (None, false);
        }
        Err(err) => {
            eprintln!("⚠️ Could not get {resource_url}: {err}");
            return (None, false);
        }
    };

    if let Some(Author { login, .. }) = result.owner {
        if owner.to_lowercase() != login.to_lowercase() {
            eprintln!("⚠️ Owner in toml file ({owner}) does not match the repo ({login})");
            let new_url = resource_url.replace(
                &format!("github.com/{owner}"),
                &format!("github.com/{login}"),
            );

            fixes.lock().unwrap().owner_mismatches.push(OwnerFix {
                old_url: resource_url.clone(),
                new_url,
            });
        }
    };

    let garmin_resource = GarminResource {
        name: repo.to_string(),
        description: Some(
            resource
                .description
                .clone()
                .unwrap_or(result.description.unwrap_or_default()),
        ),
        url: resource_url.to_string(),
        last_updated: result.pushed_at,
        is_archived: result.archived.unwrap_or_default(),
        is_closed_source: resource.closed_source,
        star_count: result.stargazers_count,
    };

    let is_old = if let Some(pushed_at) = result.pushed_at {
        pushed_at < chrono::Utc::now() - MAX_AGE_BEFORE_OLD
    } else {
        false
    };

    (Some(garmin_resource), is_old)
}

/// Will poll the GitLab API and fetch information about the repo.
async fn update_gitlab_resource(
    resource_url: String,
    resource: &TomlFileItem,
    glab: Arc<gitlab::AsyncGitlab>,
) -> (Option<GarminResource>, bool) {
    let u = url::Url::parse(&resource_url).unwrap();
    let owner_repo = u.path().strip_prefix('/').unwrap();
    let endpoint = gitlab::api::projects::Project::builder()
        .project(owner_repo)
        .build()
        .unwrap();
    let result: GitLabProject = match endpoint.query_async(glab.as_ref()).await {
        Ok(result) => result,
        Err(err) => {
            eprintln!("⚠️ Could not get {}: {err}", resource_url);
            return (None, false);
        }
    };

    let garmin_resource = GarminResource {
        name: result.name,
        description: Some(
            resource
                .description
                .clone()
                .unwrap_or(result.description.unwrap_or_default()),
        ),
        url: resource_url.to_string(),
        last_updated: Some(result.last_activity_at),
        is_archived: result.archived,
        is_closed_source: resource.closed_source,
        star_count: Some(result.star_count),
    };

    (
        Some(garmin_resource),
        result.last_activity_at < chrono::Utc::now() - MAX_AGE_BEFORE_OLD,
    )
}

/// Compare what's in the `awesome.toml` file with all the found search results based on the given
/// `keyword`. This is a manual but easy way to see which resources are not listed yet.
///
/// The output will look just like the toml file to make it easy to compare or copy/paste.
pub async fn compare(keyword: &str) -> anyhow::Result<()> {
    let resources = read_toml_file()?;
    let toml_file_keys = vec![
        resources.watch_faces.keys().collect::<HashSet<_>>(),
        resources.data_fields.keys().collect::<HashSet<_>>(),
        resources.widgets.keys().collect::<HashSet<_>>(),
        resources.device_apps.keys().collect::<HashSet<_>>(),
        resources
            .audio_content_providers
            .keys()
            .collect::<HashSet<_>>(),
        resources.barrels.keys().collect::<HashSet<_>>(),
        resources.tools.keys().collect::<HashSet<_>>(),
        resources.companion_apps.keys().collect::<HashSet<_>>(),
        resources.garmin_data.keys().collect::<HashSet<_>>(),
        resources.miscellaneous.keys().collect::<HashSet<_>>(),
    ];

    let tomle_file_urls = toml_file_keys
        .into_iter()
        .flatten()
        .map(|i| i.to_owned())
        .collect::<HashSet<String>>();

    // Store each app type in a separate `HashSet` so we can print it properly.
    let mut watch_faces = HashSet::new();
    let mut data_fields = HashSet::new();
    let mut widgets = HashSet::new();
    let mut device_apps = HashSet::new();
    let mut audio_content_providers = HashSet::new();

    let mut s = crate::search::ConnectIQSearch::new(keyword.to_string());
    while let Some(app) = s.next().await {
        if app.website_url.is_empty() {
            continue;
        }

        if !app.website_url.starts_with("https://github")
            && !app.website_url.starts_with("https://gitlab")
        {
            continue;
        }

        // A lot of URLs goes to paths in a multi repo or have a trailing slash. This list only
        // contains full repos so we only care about the repo base URL.
        let parsed_url = url::Url::parse(&app.website_url)?;
        let repo_base_url = format!(
            "{}://{}{}",
            parsed_url.scheme(),
            parsed_url.host_str().unwrap(),
            parsed_url
                .path()
                .split('/')
                .take(3)
                .collect::<Vec<_>>()
                .join("/")
        );

        if tomle_file_urls.contains(&repo_base_url) {
            continue;
        }

        let resource_type = ResourceType::try_from(app.type_id)?;
        match resource_type {
            ResourceType::WatchFace => watch_faces.insert(app.website_url),
            ResourceType::DataField => data_fields.insert(app.website_url.clone()),
            ResourceType::Widget => widgets.insert(app.website_url.clone()),
            ResourceType::DeviceApp => device_apps.insert(app.website_url.clone()),
            ResourceType::AudioContentProvider => {
                audio_content_providers.insert(app.website_url.clone())
            }
            _ => unreachable!(),
        };
    }

    println!(
        "Found {} URLs not in list\n",
        watch_faces.len()
            + data_fields.len()
            + widgets.len()
            + device_apps.len()
            + audio_content_providers.len()
    );

    for (app_set, header) in [
        (watch_faces, "watch_faces"),
        (data_fields, "data_fields"),
        (widgets, "widgets"),
        (device_apps, "device_apps"),
        (audio_content_providers, "audio_content_providers"),
    ] {
        if !app_set.is_empty() {
            println!("[{header}]");
            for u in app_set {
                println!("\"{u}\" = {{}}");
            }

            println!();
        }
    }

    Ok(())
}

/// [`ymd_date`] implements a serializer to show a more condensed date in the README. It will only
/// show YYYY-MM-DD.
mod ymd_date {
    use serde::{self, Deserialize, Deserializer, Serializer};

    const FORMAT: &str = "%Y&#x2011;%m&#x2011;%d";

    pub fn serialize<S>(
        date: &Option<chrono::DateTime<chrono::Utc>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match date {
            Some(date) => {
                let s = format!("{}", date.format(FORMAT));
                serializer.serialize_str(&s)
            }
            None => serializer.serialize_str(""),
        }
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s: Option<String> = Option::deserialize(deserializer)?;
        match s {
            Some(s) if s.is_empty() => Ok(None),
            Some(s) => s
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod test {
    use std::sync::{Arc, Mutex};

    use crate::{sorted_resources, GarminResource, TomlFileItem, TomlFixes};

    #[test]
    fn same_updated_should_sort_on_name() {
        let t0 = chrono::Utc::now();
        let t1 = t0 - std::time::Duration::from_secs(5);

        let mut r = vec![
            GarminResource {
                name: "Name A".to_string(),
                last_updated: Some(t1),
                description: None,
                url: "#".to_string(),
                is_archived: false,
                is_closed_source: false,
                star_count: None,
            },
            GarminResource {
                name: "Name C".to_string(),
                last_updated: Some(t0),
                description: None,
                url: "#".to_string(),
                is_archived: false,
                is_closed_source: false,
                star_count: None,
            },
            GarminResource {
                name: "Name B".to_string(),
                last_updated: Some(t0),
                description: None,
                url: "#".to_string(),
                is_archived: false,
                is_closed_source: false,
                star_count: None,
            },
        ];

        sorted_resources(&mut r);

        let names = r.into_iter().map(|n| n.name).collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "Name B".to_string(),
                "Name C".to_string(),
                "Name A".to_string()
            ]
        );
    }

    fn toml_items(urls: &[&str]) -> std::collections::HashMap<String, TomlFileItem> {
        urls.iter()
            .map(|url| {
                (
                    url.to_string(),
                    TomlFileItem {
                        name: None,
                        description: None,
                        closed_source: false,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn sample_resources_mixes_hosts() {
        let resources = toml_items(&[
            "https://github.com/a/one",
            "https://github.com/a/two",
            "https://github.com/a/three",
            "https://github.com/a/four",
            "https://gitlab.com/b/one",
            "https://gitlab.com/b/two",
            "https://example.com",
        ]);

        let urls = super::sample_resources(resources, 4)
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>();

        assert_eq!(
            urls,
            vec![
                "https://github.com/a/four".to_string(),
                "https://gitlab.com/b/one".to_string(),
                "https://example.com".to_string(),
                "https://github.com/a/one".to_string(),
            ]
        );
    }

    #[test]
    fn sample_resources_limit_larger_than_section() {
        let resources = toml_items(&["https://github.com/a/one", "https://gitlab.com/b/one"]);

        assert_eq!(super::sample_resources(resources, 10).len(), 2);
    }

    #[test]
    fn sample_resources_zero_limit() {
        let resources = toml_items(&["https://github.com/a/one"]);

        assert!(super::sample_resources(resources, 0).is_empty());
    }

    #[test]
    fn closed_source_is_parsed_from_toml() {
        let resources: std::collections::HashMap<String, TomlFileItem> = toml::from_str(
            r#"
            "https://example.com/closed" = { name = "Closed", closed_source = true }
            "https://example.com/open" = { name = "Open" }
            "#,
        )
        .unwrap();

        assert!(resources["https://example.com/closed"].closed_source);
        assert!(!resources["https://example.com/open"].closed_source);
    }

    #[test]
    fn only_closed_source_resources_are_marked() {
        let resources = serde_json::json!([
            { "name": "Closed", "url": "https://example.com/closed", "is_closed_source": true },
            { "name": "Open", "url": "https://example.com/open", "is_closed_source": false },
        ]);

        let output = super::resources_to_str(&resources, true);

        assert!(output.contains("[Closed](https://example.com/closed)&nbsp;🔒 |"));
        assert!(output.contains("[Open](https://example.com/open) |"));
    }

    #[test]
    fn rows_have_all_columns_without_repository_data() {
        let resources = serde_json::json!([
            { "name": "Site", "url": "https://example.com", "description": "A site", "last_updated": "" },
            { "name": "Bare", "url": "https://example.com/bare" },
        ]);

        let with_description = super::resources_to_str(&resources, true);
        let without_description = super::resources_to_str(&resources, false);

        assert!(with_description.contains("| [Site](https://example.com) | A site | | |"));
        assert!(with_description.contains("| [Bare](https://example.com/bare) | | | |"));
        assert!(without_description.contains("| [Site](https://example.com) | | |"));
    }

    #[test]
    fn description_whitespace_and_pipes_are_cleaned() {
        assert_eq!(super::table_cell_text("  a |  b\n c "), "a - b c");
        assert_eq!(super::table_cell_text("   "), "");
    }

    #[tokio::test]
    async fn test_github() {
        let empy_toml = TomlFileItem {
            name: None,
            description: None,
            closed_source: false,
        };
        let octocrab = Arc::new(super::github_client().unwrap());

        let url = "https://github.com/bombsimon/garmin-seaside";
        let fixes = Arc::new(Mutex::new(TomlFixes::default()));
        let (resource, _) =
            super::update_github_resource(url.to_string(), &empy_toml, octocrab.clone(), fixes)
                .await;

        assert!(resource.is_some());

        let resource_data = resource.unwrap();
        assert!(resource_data.star_count.unwrap_or(0) >= 1);
        assert!(resource_data.description.is_some());
        assert_eq!(resource_data.name, "garmin-seaside".to_string());
        assert_eq!(resource_data.url, url.to_string());
        assert!(!resource_data.is_archived);
    }

    #[tokio::test]
    async fn test_gitlab() {
        let empy_toml = TomlFileItem {
            name: None,
            description: None,
            closed_source: false,
        };
        let glab = Arc::new(super::gitlab_client().await.unwrap());

        let url = "https://gitlab.com/knusprjg/plotty-mcclockface";
        let (resource, _) =
            super::update_gitlab_resource(url.to_string(), &empy_toml, glab.clone()).await;

        assert!(resource.is_some());

        let resource_data = resource.unwrap();
        assert!(resource_data.star_count.unwrap_or(0) >= 1);
        assert!(resource_data.description.is_some());
        assert_eq!(resource_data.name, "Plotty McClockface".to_string());
        assert_eq!(resource_data.url, url.to_string());
        assert!(!resource_data.is_archived);
    }

    #[test]
    fn test_readme_template_rendering() {
        use crate::{resource_count_helper, resource_list_helper, Template, TEMPLATE};
        use handlebars::{no_escape, Handlebars};
        use serde_json::json;

        let template: Template = serde_json::from_value(json!({
            "updated_at": "2025-01-15",
            "resources": {
                "watch_face": {
                    "active": [
                        {
                            "name": "ActiveFace",
                            "url": "https://github.com/test/active-face",
                            "description": "An active watch face",
                            "last_updated": "2025-01-01T00:00:00Z",
                            "is_archived": false,
                            "star_count": 42
                        }
                    ],
                    "inactive": [
                        {
                            "name": "OldFace",
                            "url": "https://github.com/test/old-face",
                            "description": "An old watch face",
                            "last_updated": "2020-01-01T00:00:00Z",
                            "is_archived": true,
                            "star_count": 5
                        }
                    ]
                },
                "data_field": {
                    "active": [
                        {
                            "name": "SpeedField",
                            "url": "https://github.com/test/speed",
                            "description": "Shows speed",
                            "last_updated": "2024-06-01T00:00:00Z",
                            "is_archived": false,
                            "star_count": 10
                        }
                    ],
                    "inactive": []
                },
                "widget": { "active": [], "inactive": [] },
                "device_app": { "active": [], "inactive": [] },
                "audio_content_provider": { "active": [], "inactive": [] },
                "barrel": { "active": [], "inactive": [] },
                "companion_app": { "active": [], "inactive": [] },
                "tool": { "active": [], "inactive": [] },
                "garmin_data": { "active": [], "inactive": [] },
                "miscellaneous": { "active": [], "inactive": [] }
            }
        }))
        .expect("Failed to deserialize template");

        let mut hb = Handlebars::new();
        hb.register_escape_fn(no_escape);
        hb.register_template_string("readme", TEMPLATE).unwrap();
        hb.register_helper("resourceList", Box::new(resource_list_helper));
        hb.register_helper("resourceCount", Box::new(resource_count_helper));

        let output = hb.render("readme", &template).expect("Failed to render");
        println!("{}", output);
    }
}
