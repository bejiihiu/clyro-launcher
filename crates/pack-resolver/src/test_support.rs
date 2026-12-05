//! In-memory provider used by the crate tests.
//!
//! This is an external-boundary double only: it stands in for the network. All
//! resolver logic under test is the production code path.

use std::collections::BTreeMap;

use async_trait::async_trait;
use pack_core::{
    ArtifactHashes, ArtifactSource, ContentProvider as CatalogProvider, Dependency, DependencyId,
    DependencyKind, DependencyOrigin, DependencyRelation, Distribution, GameRef, JavaRequirement,
    LoaderRef, LoaderType, OverrideLayout, PackId, PackManifest, ReleaseChannel, Side,
    VersionConstraint,
};
use semver::Version;

use crate::error::ProviderError;
use crate::provider::{
    ContentProvider, ProjectRef, ProjectSummary, ProjectType, ProvidedArtifact, ProviderDependency,
    ProviderFile, ProviderFileRef, ProviderId, SearchQuery, VersionQuery, VersionRef,
    VersionSummary, check_provided,
};

/// Order in which the in-memory provider returns versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProviderOrder {
    /// Insertion order.
    #[default]
    Natural,
    /// Reverse insertion order, to prove the resolver sorts.
    Reversed,
}

/// Deterministic in-memory catalog.
#[derive(Clone)]
pub(crate) struct MemoryProvider {
    id: ProviderId,
    projects: BTreeMap<String, ProjectSummary>,
    versions: BTreeMap<String, Vec<VersionSummary>>,
    files: BTreeMap<String, Vec<ProviderFile>>,
    order: ProviderOrder,
    failure: Option<ProviderError>,
}

impl MemoryProvider {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: ProviderId::new(id).expect("valid provider id"),
            projects: BTreeMap::new(),
            versions: BTreeMap::new(),
            files: BTreeMap::new(),
            order: ProviderOrder::Natural,
            failure: None,
        }
    }

    pub(crate) fn add_project(&mut self, project: ProjectSummary) {
        self.projects.insert(project.project_id.clone(), project);
    }

    pub(crate) fn add_version(&mut self, project_id: &str, version: VersionSummary) {
        self.versions
            .entry(project_id.to_owned())
            .or_default()
            .push(version);
    }

    pub(crate) fn set_versions(&mut self, project_id: &str, versions: Vec<VersionSummary>) {
        self.versions.insert(project_id.to_owned(), versions);
    }

    pub(crate) fn add_file(&mut self, version_id: &str, file: ProviderFile) {
        let bucket = self.files.entry(version_id.to_owned()).or_default();
        bucket.retain(|existing| existing.file_id != file.file_id);
        bucket.push(file);
    }

    pub(crate) fn set_dependencies(
        &mut self,
        version_id: &str,
        dependencies: Vec<ProviderDependency>,
    ) {
        for versions in self.versions.values_mut() {
            for version in versions {
                if version.version_id == version_id {
                    version.dependencies = dependencies.clone();
                }
            }
        }
    }

    pub(crate) fn set_order(&mut self, order: ProviderOrder) {
        self.order = order;
    }

    pub(crate) fn set_failure(&mut self, failure: Option<ProviderError>) {
        self.failure = failure;
    }

    fn fail(&self) -> Result<(), ProviderError> {
        match &self.failure {
            Some(failure) => Err(failure.clone()),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl ContentProvider for MemoryProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError> {
        self.fail()?;
        let needle = query.text.to_ascii_lowercase();
        Ok(self
            .projects
            .values()
            .filter(|project| project.title.to_ascii_lowercase().contains(&needle))
            .take(query.limit)
            .cloned()
            .collect())
    }

    async fn project(&self, project_id: &str) -> Result<ProjectSummary, ProviderError> {
        self.fail()?;
        self.projects
            .values()
            .find(|project| {
                project.project_id == project_id || project.slug.as_deref() == Some(project_id)
            })
            .cloned()
            .ok_or_else(|| ProviderError::NotFound {
                provider: self.id.to_string(),
                kind: "project",
                id: project_id.to_owned(),
            })
    }

    async fn versions(&self, query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError> {
        self.fail()?;
        let mut versions = self
            .versions
            .get(&query.project_id)
            .cloned()
            .unwrap_or_default();
        if let Some(game_version) = &query.game_version {
            versions.retain(|version| {
                version.game_versions.is_empty() || version.game_versions.contains(game_version)
            });
        }
        if let Some(loader) = query.loader {
            versions
                .retain(|version| version.loaders.is_empty() || version.loaders.contains(&loader));
        }
        if self.order == ProviderOrder::Reversed {
            versions.reverse();
        }
        Ok(versions)
    }

    async fn version_files(&self, version_id: &str) -> Result<Vec<ProviderFileRef>, ProviderError> {
        self.fail()?;
        let files = self.files.get(version_id).cloned().unwrap_or_default();
        if files.is_empty() {
            return Err(ProviderError::NotFound {
                provider: self.id.to_string(),
                kind: "version files",
                id: version_id.to_owned(),
            });
        }
        Ok(files.iter().map(ProviderFile::file_ref).collect())
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        self.fail()?;
        let found = match source {
            ArtifactSource::Modrinth {
                version_id,
                file_id,
                project_id,
            } => self
                .files
                .get(version_id)
                .and_then(|files| files.iter().find(|file| &file.file_id == file_id))
                .filter(|file| &file.project.project_id == project_id),
            ArtifactSource::Direct { url } => self
                .files
                .values()
                .flatten()
                .find(|file| file.url.as_deref() == Some(url.as_str())),
            ArtifactSource::Embedded { path } => self
                .files
                .values()
                .flatten()
                .find(|file| file.filename == *path),
            ArtifactSource::Git { commit, path, .. } => self.files.get(commit).and_then(|files| {
                files
                    .iter()
                    .find(|file| file.filename == path.rsplit('/').next().unwrap_or(path))
            }),
            ArtifactSource::ArtifactStore { object, .. } => self
                .files
                .values()
                .flatten()
                .find(|file| file.file_id == *object),
            _ => None,
        };
        found.cloned().ok_or_else(|| ProviderError::NotFound {
            provider: self.id.to_string(),
            kind: "file",
            id: source.kind_tag().to_owned(),
        })
    }

    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        let file = self.resolve_file(source).await?;
        if let Some(provided) = provided
            && let Err(reason) = check_provided(&file, provided)
        {
            return Err(ProviderError::InvalidResponse {
                provider: self.id.to_string(),
                message: reason,
            });
        }
        Ok(file)
    }
}

pub(crate) fn project(provider: &str, project_id: &str, title: &str) -> ProjectSummary {
    ProjectSummary {
        provider: ProviderId::new(provider).expect("valid provider id"),
        project_id: project_id.to_owned(),
        slug: Some(project_id.to_ascii_lowercase()),
        title: title.to_owned(),
        project_type: ProjectType::Mod,
        authors: vec!["Tester".to_owned()],
        license: Some("MIT".to_owned()),
        project_url: None,
        game_versions: Vec::new(),
        loaders: Vec::new(),
    }
}

pub(crate) fn version(
    provider: &str,
    project_id: &str,
    version_id: &str,
    version_number: &str,
    channel: ReleaseChannel,
    game_version: &str,
    loader: LoaderType,
) -> VersionSummary {
    VersionSummary {
        provider: ProviderId::new(provider).expect("valid provider id"),
        project_id: project_id.to_owned(),
        version_id: version_id.to_owned(),
        version_number: version_number.to_owned(),
        channel,
        game_versions: vec![game_version.to_owned()],
        loaders: vec![loader],
        dependencies: Vec::new(),
        files: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn file(
    provider: &str,
    project_id: &str,
    version_id: &str,
    version_number: &str,
    file_id: &str,
    filename: &str,
    size: u64,
    sha256: &str,
    distribution_allowed: bool,
) -> ProviderFile {
    ProviderFile {
        provider: ProviderId::new(provider).expect("valid provider id"),
        project: ProjectRef {
            project_id: project_id.to_owned(),
            slug: Some(project_id.to_ascii_lowercase()),
            title: project_id.to_owned(),
            authors: vec!["Tester".to_owned()],
            license: Some("MIT".to_owned()),
            project_url: None,
        },
        version: VersionRef {
            version_id: version_id.to_owned(),
            version_number: version_number.to_owned(),
            channel: ReleaseChannel::Stable,
            game_versions: vec!["1.21.1".to_owned()],
            loaders: vec![LoaderType::Fabric],
        },
        file_id: file_id.to_owned(),
        filename: filename.to_owned(),
        size,
        hashes: ArtifactHashes::from_sha256(sha256),
        distribution_allowed,
        url: Some(format!("https://cdn.example.org/{filename}")),
        local_path: None,
        side: Side::Both,
    }
}

pub(crate) fn manifest(
    game_version: &str,
    loader: Option<LoaderType>,
    java: Option<u32>,
    dependencies: Vec<Dependency>,
) -> PackManifest {
    PackManifest {
        schema_version: 1,
        id: PackId::new("com.example.pack").expect("valid pack id"),
        name: "Example".to_owned(),
        version: Version::new(1, 0, 0),
        summary: None,
        description: None,
        authors: Vec::new(),
        license: None,
        links: pack_core::Links::default(),
        game: GameRef::minecraft(game_version),
        loader: loader.map(|loader| LoaderRef::new(loader, "0.16.9")),
        java: java.map(JavaRequirement::exact),
        distribution: Distribution::default(),
        requires: Vec::new(),
        dependencies,
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    }
}

pub(crate) fn dependency(
    id: &str,
    project_id: &str,
    target: &str,
    relation: DependencyRelation,
    constraint: Option<&str>,
) -> Dependency {
    let target = if relation == DependencyRelation::Incompatible {
        ""
    } else {
        target
    };
    Dependency {
        id: DependencyId::new(id).expect("valid dependency id"),
        kind: DependencyKind::Mod,
        origin: DependencyOrigin::Provider {
            provider: CatalogProvider::Modrinth,
            project_id: project_id.to_owned(),
        },
        version: constraint.map(|constraint| {
            VersionConstraint::parse(constraint).expect("valid version constraint")
        }),
        target: target.to_owned(),
        side: Side::Both,
        relation,
        size: None,
        hashes: pack_core::ArtifactHashes::default(),
    }
}
