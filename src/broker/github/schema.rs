//! GitHub's GraphQL output types and where each object type stands
//! against the repo fence (docs/architecture/credentials/gh.md, *The type
//! graph*).
//!
//! `type-graph.json` is GitHub's public schema reduced by
//! `scripts/gh-type-graph.py` to every object, interface and union
//! reachable from `Query` and `Mutation`: each field's named return type,
//! each abstract type's possible object types, the fields returning lists
//! and those taking a required argument. A field whose type isn't in the
//! graph is a leaf.
//!
//! [`class_of`] places an object type: derived from the graph where a rule
//! can tell ([`derived`]), else from the hand tables ([`OWNED`], [`FREE`],
//! [`CONTAINED`], [`DENIED`]). The tests hold every reachable object type
//! to exactly one class.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

/// Where an object stands against the repo fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A repository: kept when in the fence or public.
    Repository,
    /// Owned by the object at the end of this field path: kept iff that
    /// object is.
    Owned(&'static [&'static str]),
    /// Holds nothing of a repository by itself: kept; its child objects
    /// are placed on their own.
    Free,
    /// Private content in no repository: always pruned.
    Denied,
}

#[derive(Deserialize)]
struct Graph {
    objects: BTreeMap<String, BTreeMap<String, String>>,
    interfaces: BTreeMap<String, Interface>,
    unions: BTreeMap<String, Vec<String>>,
    #[cfg_attr(not(test), allow(dead_code))]
    lists: BTreeMap<String, BTreeSet<String>>,
    required: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize)]
struct Interface {
    fields: BTreeMap<String, String>,
    possible: Vec<String>,
}

fn graph() -> &'static Graph {
    static GRAPH: OnceLock<Graph> = OnceLock::new();
    GRAPH.get_or_init(|| serde_json::from_str(include_str!("type-graph.json")).expect("type-graph.json parses"))
}

fn fields_of(ty: &str) -> Option<&'static BTreeMap<String, String>> {
    let g = graph();
    g.objects.get(ty).or_else(|| g.interfaces.get(ty).map(|i| &i.fields))
}

/// The named return type of `ty.field`. `__typename` is a leaf of every
/// composite type. `Query.__schema` and `Query.__type` answer `__Schema`
/// and `__Type`, which aren't composite here: an introspection subtree is
/// GitHub's public schema, not repository data, so the read fence leaves
/// it as GitHub answers it.
pub fn field_type(ty: &str, field: &str) -> Option<&'static str> {
    match (ty, field) {
        (_, "__typename") if is_composite(ty) => return Some("String"),
        ("Query", "__schema") => return Some("__Schema"),
        ("Query", "__type") => return Some("__Type"),
        _ => {}
    }
    fields_of(ty)?.get(field).map(String::as_str)
}

/// `ty.field` returns a list (of a composite type). Only the tests ask:
/// they hold every `Owned` path to single objects, as the prune reads an
/// owner.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_list(ty: &str, field: &str) -> bool {
    graph().lists.get(ty).is_some_and(|f| f.contains(field))
}

/// `ty.field` can't be selected without an argument.
pub fn takes_required_argument(ty: &str, field: &str) -> bool {
    graph().required.get(ty).is_some_and(|f| f.contains(field))
}

/// The object types an interface or union can be; empty for any other type.
pub fn possible(ty: &str) -> &'static [String] {
    let g = graph();
    match g.interfaces.get(ty) {
        Some(i) => &i.possible,
        None => g.unions.get(ty).map_or(&[], Vec::as_slice),
    }
}

/// Every interface of the graph, sorted.
pub fn interfaces() -> impl Iterator<Item = &'static str> {
    graph().interfaces.keys().map(String::as_str)
}

pub fn is_object(ty: &str) -> bool {
    graph().objects.contains_key(ty)
}

pub fn is_abstract(ty: &str) -> bool {
    let g = graph();
    g.interfaces.contains_key(ty) || g.unions.contains_key(ty)
}

pub fn is_composite(ty: &str) -> bool {
    is_object(ty) || is_abstract(ty)
}

/// The class of object type `ty`; `None` when the graph has no such object
/// type or nothing classifies it.
pub fn class_of(ty: &str) -> Option<Class> {
    if !is_object(ty) {
        return None;
    }
    derived(ty).or_else(|| hand(ty).first().copied())
}

/// What the graph alone says: `Repository`; connections, edges, mutation
/// payloads and `PageInfo` are containers (`Free`); a type whose
/// argument-less `repository` field is a `Repository` is owned by it.
fn derived(ty: &str) -> Option<Class> {
    if ty == "Repository" {
        return Some(Class::Repository);
    }
    if ty == "PageInfo" || ["Connection", "Edge", "Payload"].iter().any(|s| ty.ends_with(s)) {
        return Some(Class::Free);
    }
    // `repository(name:)` on `Query`, `User` and `Organization` looks a
    // repository up; it doesn't own them.
    (field_type(ty, "repository") == Some("Repository") && !takes_required_argument(ty, "repository"))
        .then_some(Class::Owned(&["repository"]))
}

/// Every hand classification of `ty` (the tests require at most one, and
/// none for a derived type).
fn hand(ty: &str) -> Vec<Class> {
    let mut out: Vec<Class> = OWNED.iter().filter(|(t, _)| *t == ty).map(|(_, p)| Class::Owned(p)).collect();
    for (table, class) in [(FREE, Class::Free), (CONTAINED, Class::Free), (DENIED, Class::Denied)] {
        out.extend(table.iter().filter(|t| **t == ty).map(|_| class));
    }
    out
}

/// Object types owned by the object at a path, for those the
/// `repository` rule doesn't derive. An event is owned by the issue, pull
/// request or other subject whose timeline it's in, since `node(id:)`
/// fetches it alone. A path ending on an interface or union is placed by
/// the object it answers.
pub const OWNED: &[(&str, &[&str])] = &[
    ("AddedToMergeQueueEvent", &["pullRequest"]),
    ("AddedToStackEvent", &["pullRequest"]),
    ("AssignedEvent", &["assignable"]),
    ("AutoMergeDisabledEvent", &["pullRequest"]),
    ("AutoMergeEnabledEvent", &["pullRequest"]),
    ("AutoMergeRequest", &["pullRequest"]),
    ("AutoRebaseEnabledEvent", &["pullRequest"]),
    ("AutoSquashEnabledEvent", &["pullRequest"]),
    ("AutomaticBaseChangeFailedEvent", &["pullRequest"]),
    ("AutomaticBaseChangeSucceededEvent", &["pullRequest"]),
    ("BaseRefChangedEvent", &["pullRequest"]),
    ("BaseRefDeletedEvent", &["pullRequest"]),
    ("BaseRefForcePushedEvent", &["pullRequest"]),
    // The blocking/blocked, parent and sub-issue events name only the other
    // issue; it's the one path to a repository they have.
    ("BlockedByAddedEvent", &["blockingIssue"]),
    ("BlockedByRemovedEvent", &["blockingIssue"]),
    ("BlockingAddedEvent", &["blockedIssue"]),
    ("BlockingRemovedEvent", &["blockedIssue"]),
    ("BranchProtectionRuleConflict", &["branchProtectionRule"]),
    ("BypassForcePushAllowance", &["branchProtectionRule"]),
    ("BypassPullRequestAllowance", &["branchProtectionRule"]),
    ("ClosedEvent", &["closable"]),
    // Both targets are in the compared repository, as the marker pass
    // refuses a `headRef` naming another fork.
    ("Comparison", &["baseTarget"]),
    ("ConnectedEvent", &["subject"]),
    ("ConvertToDraftEvent", &["pullRequest"]),
    ("ConvertedToDiscussionEvent", &["discussion"]),
    ("CreatedIssueContribution", &["issue"]),
    ("CreatedPullRequestContribution", &["pullRequest"]),
    // In the target's timeline; the source is placed on its own.
    ("CrossReferencedEvent", &["target"]),
    ("DemilestonedEvent", &["subject"]),
    ("DeployedEvent", &["pullRequest"]),
    ("DeploymentEnvironmentChangedEvent", &["pullRequest"]),
    ("DeploymentStatus", &["deployment"]),
    ("DisconnectedEvent", &["subject"]),
    ("DiscussionComment", &["discussion"]),
    ("DiscussionPoll", &["discussion"]),
    ("DiscussionPollOption", &["poll"]),
    ("HeadRefDeletedEvent", &["pullRequest"]),
    ("HeadRefForcePushedEvent", &["pullRequest"]),
    ("HeadRefRestoredEvent", &["pullRequest"]),
    ("IssueCommentPinnedEvent", &["issueComment"]),
    ("IssueCommentUnpinnedEvent", &["issueComment"]),
    ("LabeledEvent", &["labelable"]),
    ("LinkedBranch", &["ref"]),
    ("LockedEvent", &["lockable"]),
    // In the duplicate's timeline.
    ("MarkedAsDuplicateEvent", &["duplicate"]),
    ("MergeQueueEntry", &["pullRequest"]),
    ("MergedEvent", &["pullRequest"]),
    ("MilestonedEvent", &["subject"]),
    ("PackageFile", &["packageVersion"]),
    ("PackageTag", &["version"]),
    // A package without a repository has no owner, so it's pruned.
    ("PackageVersion", &["package"]),
    ("ParentIssueAddedEvent", &["parent"]),
    ("ParentIssueRemovedEvent", &["parent"]),
    // A repository's label, suggested for an issue of that repository.
    ("PendingLabelSuggestion", &["label"]),
    ("PinnedEvent", &["issue"]),
    ("PinnedIssueComment", &["issue"]),
    ("PullRequestCommit", &["pullRequest"]),
    ("PullRequestRevisionMarker", &["pullRequest"]),
    ("PullRequestStackEntry", &["pullRequest"]),
    ("PushAllowance", &["branchProtectionRule"]),
    ("Reaction", &["reactable"]),
    ("ReactionGroup", &["subject"]),
    ("ReadyForReviewEvent", &["pullRequest"]),
    // In the subject's timeline; the commit is placed on its own.
    ("ReferencedEvent", &["subject"]),
    ("ReleaseAsset", &["release"]),
    ("RemovedFromMergeQueueEvent", &["pullRequest"]),
    ("RemovedFromStackEvent", &["pullRequest"]),
    ("RenamedTitleEvent", &["subject"]),
    ("ReopenedEvent", &["closable"]),
    // `repository` is a `RepositoryInfo`, which only a `Repository` is.
    ("RepositoryInvitation", &["repository"]),
    ("ReviewDismissalAllowance", &["branchProtectionRule"]),
    ("ReviewDismissedEvent", &["pullRequest"]),
    ("ReviewRequest", &["pullRequest"]),
    ("ReviewRequestRemovedEvent", &["pullRequest"]),
    ("ReviewRequestedEvent", &["pullRequest"]),
    ("Status", &["commit"]),
    ("StatusCheckRollup", &["commit"]),
    ("StatusContext", &["commit"]),
    ("SubIssueAddedEvent", &["subIssue"]),
    ("SubIssueRemovedEvent", &["subIssue"]),
    ("TransferredEvent", &["issue"]),
    ("UnassignedEvent", &["assignable"]),
    ("UnlabeledEvent", &["labelable"]),
    ("UnlockedEvent", &["lockable"]),
    ("UnmarkedAsDuplicateEvent", &["duplicate"]),
    ("UnpinnedEvent", &["issue"]),
    ("WorkflowRun", &["checkSuite"]),
    ("WorkflowRunFile", &["run"]),
];

/// Object types holding nothing of a repository: public profiles and
/// listings, GitHub-wide data, and the roots.
pub const FREE: &[&str] = &[
    "App",
    "Bot",
    "CVSS",
    "CWE",
    "CodeOfConduct",
    // A user's contribution counts, private ones included only as counts.
    "ContributionCalendar",
    "ContributionCalendarDay",
    "ContributionCalendarMonth",
    "ContributionCalendarWeek",
    "ContributionsCollection",
    "CopilotEndpoints",
    "CvssSeverities",
    "EPSS",
    "GenericHovercardContext",
    "GitHubMetadata",
    "Hovercard",
    // An organization's issue type names.
    "IssueType",
    "JoinedGitHubContribution",
    "Language",
    "License",
    "LicenseRule",
    "Mannequin",
    "MarketplaceCategory",
    "MarketplaceListing",
    "Mutation",
    "Organization",
    "OrganizationTeamsHovercardContext",
    "OrganizationsHovercardContext",
    "ProfileItemShowcase",
    "PublicKey",
    "Query",
    "RateLimit",
    // A repository's settings, reached under the repository or in the
    // payload of the write updating them, which the write fence places.
    "RepositoryCopilotCodeReviewEffort",
    "RepositoryCopilotCodeReviewSettings",
    "RepositoryInteractionAbility",
    // A topic and its URL, not the repository's.
    "RepositoryTopic",
    "RestrictedContribution",
    // The advisory database is public.
    "SecurityAdvisory",
    "SecurityAdvisoryIdentifier",
    "SecurityAdvisoryPackage",
    "SecurityAdvisoryPackageVersion",
    "SecurityAdvisoryReference",
    "SecurityVulnerability",
    "SocialAccount",
    "SponsorsGoal",
    "SponsorsListingFeaturedItem",
    "SponsorsTier",
    // Membership and names; gh shows teams as reviewers.
    "Team",
    "Topic",
    "User",
    "UserListSuggestion",
    "UserStatus",
    "ViewerHovercardContext",
];

/// Object types that hold a repository's data but name no owner: `Free`,
/// because every path to them from `Query` or `Mutation` goes through an
/// object placed otherwise (a test holds that), so their owner's prune
/// takes them along. None is a `Node`: `node(id:)` would reach it alone.
pub const CONTAINED: &[&str] = &[
    "ActorLocation",
    "Blame",
    "BlameRange",
    "BranchNamePatternParameters",
    "CheckAnnotation",
    "CheckAnnotationPosition",
    "CheckAnnotationSpan",
    "CheckRunStateCount",
    "CheckStep",
    "CodeCoverageParameters",
    "CodeQualityParameters",
    "CodeScanningParameters",
    "CodeScanningTool",
    "CommitAuthorEmailPatternParameters",
    "CommitMessagePatternParameters",
    "CommitterEmailPatternParameters",
    "ContentWarning",
    "ContributingGuidelines",
    "CopilotCodeReviewParameters",
    "CopilotCodeReviewSource",
    "DependabotUpdateError",
    "DeploymentProtectionRule",
    "DeploymentRequest",
    "DismissalRestriction",
    "FileExtensionRestrictionParameters",
    "FilePathRestrictionParameters",
    "FundingLink",
    "GitActor",
    "GpgSignature",
    "IssueDependenciesSummary",
    "IssueFieldTimelineOption",
    "IssueTemplate",
    "IssueUpdateIntent",
    "MaxFilePathLengthParameters",
    "MaxFileSizeParameters",
    "MergeQueueConfiguration",
    "MergeQueueParameters",
    "OrganizationPropertyConditionTarget",
    "OrganizationPropertyTargetDefinition",
    "PackageStatistics",
    "PackageVersionStatistics",
    "PermissionSource",
    "PlanningStatusCategory",
    "ProjectProgress",
    "ProjectV2ItemFieldLabelValue",
    "ProjectV2ItemFieldMilestoneValue",
    "ProjectV2ItemFieldPullRequestValue",
    "ProjectV2ItemFieldReviewerValue",
    "ProjectV2ItemFieldUserValue",
    "ProjectV2ItemIssueFieldValue",
    "ProjectV2IterationFieldConfiguration",
    "ProjectV2IterationFieldIteration",
    "ProjectV2MultiSelectFieldOption",
    "ProjectV2SingleSelectFieldOption",
    "ProjectV2SortBy",
    "ProjectV2SortByField",
    "ProjectV2ViewConfiguration",
    "PropertyTargetDefinition",
    "PullRequestChangedFile",
    "PullRequestCreationCapConfig",
    "PullRequestParameters",
    "RefNameConditionTarget",
    "RefUpdateRule",
    "RepositoryCodeowners",
    "RepositoryCodeownersError",
    "RepositoryContactLink",
    "RepositoryCustomPropertyValue",
    "RepositoryIdConditionTarget",
    "RepositoryNameConditionTarget",
    "RepositoryPlanFeatures",
    "RepositoryPropertyConditionTarget",
    "RepositoryRuleConditions",
    "RequiredDeploymentsParameters",
    "RequiredReviewerConfiguration",
    "RequiredStatusCheckDescription",
    "RequiredStatusChecksParameters",
    "SmimeSignature",
    "SshSignature",
    "StatusCheckConfiguration",
    "StatusContextStateCount",
    "SubIssuesSummary",
    "Submodule",
    "SuggestedReviewer",
    "SuggestedReviewerActor",
    "TagNamePatternParameters",
    "TextMatchHighlight",
    "UnknownSignature",
    "UpdateParameters",
    "UserEmailMetadata",
    "WorkflowFileReference",
    "WorkflowsParameters",
];

/// Object types always pruned: private content in no repository (gists,
/// draft issues, projects, saved replies, star lists, org and enterprise
/// administration, audit logs, identities, sponsorship finances), and
/// repository data with no field path to its repository.
pub const DENIED: &[&str] = &[
    // No path to the issue whose timeline they're in.
    "AddedToProjectEvent",
    "AddedToProjectV2Event",
    "AnnouncementBanner",
    "CommentDeletedEvent",
    "ConvertedFromDraftEvent",
    "ConvertedNoteToIssueEvent",
    // A repository's key, with no path to the repository.
    "DeployKey",
    // A review comment on a deployment, with no path to the repository.
    "DeploymentReview",
    "DraftIssue",
    "Enterprise",
    "EnterpriseAdministratorInvitation",
    "EnterpriseBillingInfo",
    "EnterpriseCopilotCodeReviewPolicy",
    "EnterpriseIdentityProvider",
    "EnterpriseMemberInvitation",
    "EnterpriseOwnerInfo",
    "EnterpriseRepositoryInfo",
    "EnterpriseServerInstallation",
    "EnterpriseServerUserAccount",
    "EnterpriseServerUserAccountEmail",
    "EnterpriseServerUserAccountsUpload",
    "EnterpriseTeam",
    "EnterpriseUserAccount",
    // A repository's environment, with no path to the repository.
    "Environment",
    "ExternalIdentity",
    "ExternalIdentityAttribute",
    "ExternalIdentitySamlAttributes",
    "ExternalIdentityScimAttributes",
    "Gist",
    "GistComment",
    "GistFile",
    "IpAllowListEntry",
    // Organization issue fields; their values and events have no path to
    // the issue.
    "IssueFieldAddedEvent",
    "IssueFieldChangedEvent",
    "IssueFieldDate",
    "IssueFieldDateValue",
    "IssueFieldMultiSelect",
    "IssueFieldMultiSelectValue",
    "IssueFieldNumber",
    "IssueFieldNumberValue",
    "IssueFieldRemovedEvent",
    "IssueFieldSingleSelect",
    "IssueFieldSingleSelectOption",
    "IssueFieldSingleSelectValue",
    "IssueFieldText",
    "IssueFieldTextValue",
    // No path to their issue, and their `intent` holds an agent's rationale
    // about it.
    "IssueTypeAddedEvent",
    "IssueTypeChangedEvent",
    "IssueTypeRemovedEvent",
    "MemberFeatureRequestNotification",
    "MembersCanDeleteReposClearAuditEntry",
    "MembersCanDeleteReposDisableAuditEntry",
    "MembersCanDeleteReposEnableAuditEntry",
    "MentionedEvent",
    "MigrationSource",
    "MovedColumnsInProjectEvent",
    "OIDCProvider",
    "OauthApplicationCreateAuditEntry",
    "OrgAddBillingManagerAuditEntry",
    "OrgAddMemberAuditEntry",
    "OrgBlockUserAuditEntry",
    "OrgConfigDisableCollaboratorsOnlyAuditEntry",
    "OrgConfigEnableCollaboratorsOnlyAuditEntry",
    "OrgCreateAuditEntry",
    "OrgDisableOauthAppRestrictionsAuditEntry",
    "OrgDisableSamlAuditEntry",
    "OrgDisableTwoFactorRequirementAuditEntry",
    "OrgEnableOauthAppRestrictionsAuditEntry",
    "OrgEnableSamlAuditEntry",
    "OrgEnableTwoFactorRequirementAuditEntry",
    "OrgInviteMemberAuditEntry",
    "OrgInviteToBusinessAuditEntry",
    "OrgOauthAppAccessApprovedAuditEntry",
    "OrgOauthAppAccessBlockedAuditEntry",
    "OrgOauthAppAccessDeniedAuditEntry",
    "OrgOauthAppAccessRequestedAuditEntry",
    "OrgOauthAppAccessUnblockedAuditEntry",
    "OrgRemoveBillingManagerAuditEntry",
    "OrgRemoveMemberAuditEntry",
    "OrgRemoveOutsideCollaboratorAuditEntry",
    "OrgRestoreMemberAuditEntry",
    "OrgRestoreMemberMembershipOrganizationAuditEntryData",
    "OrgRestoreMemberMembershipTeamAuditEntryData",
    "OrgUnblockUserAuditEntry",
    "OrgUpdateDefaultRepositoryPermissionAuditEntry",
    "OrgUpdateMemberAuditEntry",
    "OrgUpdateMemberRepositoryCreationPermissionAuditEntry",
    "OrgUpdateMemberRepositoryInvitationPermissionAuditEntry",
    "OrganizationCopilotCodeReviewDefaultEffort",
    "OrganizationCopilotCodeReviewPolicy",
    "OrganizationCopilotCodeReviewRunnerConfiguration",
    "OrganizationCopilotCodeReviewSettings",
    "OrganizationIdentityProvider",
    "OrganizationInvitation",
    "OrganizationMigration",
    // Suggestions for an issue they have no path to.
    "PendingAssigneeSuggestion",
    "PendingCloseSuggestion",
    "PendingFieldSuggestion",
    "PendingTypeSuggestion",
    "PlanningStatus",
    "Project",
    "ProjectCard",
    "ProjectColumn",
    "ProjectV2",
    "ProjectV2Field",
    "ProjectV2Item",
    "ProjectV2ItemFieldDateValue",
    "ProjectV2ItemFieldIterationValue",
    "ProjectV2ItemFieldMultiSelectValue",
    "ProjectV2ItemFieldNumberValue",
    "ProjectV2ItemFieldSingleSelectValue",
    "ProjectV2ItemFieldTextValue",
    "ProjectV2ItemStatusChangedEvent",
    "ProjectV2IterationField",
    "ProjectV2MultiSelectField",
    "ProjectV2SingleSelectField",
    "ProjectV2StatusUpdate",
    "ProjectV2View",
    "ProjectV2Workflow",
    // A stack of pull requests, with no path to their repository.
    "PullRequestStack",
    "RemovedFromProjectEvent",
    "RemovedFromProjectV2Event",
    "RepositoryCustomProperty",
    "RepositoryMigration",
    // A ruleset's source may be an organization or an enterprise, so no
    // path places it.
    "RepositoryRule",
    "RepositoryRuleset",
    "RepositoryRulesetBypassActor",
    "RepositoryVisibilityChangeDisableAuditEntry",
    "RepositoryVisibilityChangeEnableAuditEntry",
    // The review state of a pull request named only by the hovercard's
    // argument.
    "ReviewStatusHovercardContext",
    "SavedReply",
    "SponsorAndLifetimeValue",
    "SponsorsActivity",
    // Billing, payout and contact details next to the public profile.
    "SponsorsListing",
    "SponsorsTierAdminInfo",
    "Sponsorship",
    "SponsorshipNewsletter",
    "StripeConnectAccount",
    // `subscribable` may be a team, which places nothing.
    "SubscribedEvent",
    "TeamAddMemberAuditEntry",
    "TeamChangeParentTeamAuditEntry",
    "TeamRemoveMemberAuditEntry",
    // Fragments of a search hit, on its edge next to the hit's own prune.
    "TextMatch",
    "UnsubscribedEvent",
    // No path to the issue whose timeline it's in.
    "UserBlockedEvent",
    // An edit's diff, with no path to the edited comment.
    "UserContentEdit",
    "UserList",
    "UserNamespaceRepository",
    "VerifiableDomain",
    // A repository's workflow, with no path to the repository.
    "Workflow",
];

#[cfg(test)]
mod tests;
